//! High-level query layer over the Store.
//!
//! Wraps raw store methods with name-based lookup, structured response types,
//! and JSON serialization for the MCP layer.

mod rust_cli;
mod rust_crates;

pub(crate) use rust_cli::Cache as RustCliCache;

use crate::store::{
    FileEntry, ImpactTarget, InterruptSource, MapBoundaryMatch, MapBoundaryScope,
    ProjectHistoryHit, Store, Symbol, TaskSpecHit,
};
use serde::Serialize;
#[cfg(test)]
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct SymbolHit {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Extra locations when this hit collapses several declarations of one
    /// symbol (e.g. C# partial classes across files). `file`/`line` still point
    /// to the canonical (lex-first) declaration; this list includes every
    /// declaration, canonical one included.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<SymbolLocation>>,
    /// Decorators / attributes / modifiers from source (e.g. `",Fact,"`,
    /// `",partial,sealed,"`). Skipped from output when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decorators: Option<String>,
    /// Graph-edge precision for this symbol's language, when the query presents
    /// it as search, dependency, or unreferenced evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub precision: Option<EdgePrecision>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolLocation {
    pub file: String,
    pub line: u32,
}

impl From<Symbol> for SymbolHit {
    fn from(s: Symbol) -> Self {
        Self {
            name: s.name,
            kind: s.kind,
            file: s.file_path,
            line: s.line_start,
            signature: s.signature,
            locations: None,
            decorators: s.decorators,
            precision: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub collapse_partials: bool,
    /// Effective result total after partial-type grouping. Null when the raw
    /// candidate work cap prevents complete grouping.
    pub total: Option<u32>,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_work_limit: Option<u32>,
    pub raw_candidate_total: u32,
    pub raw_candidates_examined: u32,
    pub results: Vec<SymbolHit>,
    pub precision_notes: Vec<String>,
}

pub const SEARCH_DEFAULT_TOP: u32 = 100;
pub const SEARCH_MAX_TOP: u32 = 200;
pub const SEARCH_RAW_WORK_LIMIT: u32 = 500;

pub const SEARCH_BATCH_MAX_NAMES: usize = 8;
pub const SEARCH_BATCH_DEFAULT_TOP: u32 = 10;
pub const SEARCH_BATCH_MAX_TOP: u32 = 25;

#[derive(Debug, Serialize)]
pub struct SearchBatchResponse {
    pub query_count: usize,
    pub truncated: bool,
    pub queries: Vec<SearchResponse>,
}

#[derive(Debug)]
pub enum SearchBatchError {
    Query(rusqlite::Error),
    SnapshotChanged,
}

impl From<rusqlite::Error> for SearchBatchError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Query(error)
    }
}

pub fn valid_search_batch_names(names: &[&str]) -> bool {
    !names.is_empty()
        && names.len() <= SEARCH_BATCH_MAX_NAMES
        && names.iter().enumerate().all(|(index, name)| {
            !name.trim().is_empty()
                && name.len() <= 1024
                && !name.chars().any(char::is_control)
                && !names[..index].contains(name)
        })
}

#[derive(Debug, Serialize)]
pub struct CallersResponse {
    pub target: String,
    pub edge_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    /// How many definitions share `target`'s name. Edges resolve by name, so
    /// > 1 means these callers pool across several same-named symbols.
    pub name_collision: u32,
    pub callers: Vec<SymbolHit>,
    pub precision_notes: Vec<String>,
}

pub const CALLERS_DEFAULT_TOP: u32 = 100;
pub const CALLERS_MAX_TOP: u32 = 500;

/// Confidence and resolution metadata for a set of graph edges.
///
/// AST extraction does not establish compiler symbol identity. Candidate
/// resolution is name-based for every language; C/C++ has additional gaps.
#[derive(Debug, Clone, Serialize)]
pub struct EdgePrecision {
    /// `"medium"`, `"low"`, or `"unknown"` for this name-based graph.
    pub confidence: &'static str,
    /// Extraction strategy: `"syntactic"` AST edges or `"heuristic"` leaf names.
    /// Neither value implies type or compiler resolution.
    pub resolution: &'static str,
    pub target_resolution: &'static str,
    /// Known gaps for this language's edge extraction.
    pub limitations: Vec<&'static str>,
}

/// Edge precision derived from a file path's extension.
pub fn lang_precision(file_path: &str) -> EdgePrecision {
    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut precision = match ext.as_str() {
        "rs" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "trait-object and function-pointer dispatch not resolved",
                "macros not expanded",
                "macro-body and function-value references do not prove invocation",
                "unsupported or over-budget macro bodies may omit references",
                "wildcard-imported function values not resolved",
            ],
        },
        "go" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "interface and function-value dispatch not resolved",
                "reflection and generated code not tracked",
            ],
        },
        "java" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "reflection not tracked",
                "generics and overloads not resolved at call sites",
            ],
        },
        "cs" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "reflection not tracked",
                "delegates and overloads not resolved",
            ],
        },
        "py" | "pyi" => EdgePrecision {
            confidence: "medium",
            resolution: "heuristic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "obj.method() matched by leaf name only — no type inference",
                "dynamic attributes not tracked",
            ],
        },
        "ts" | "mts" | "cts" | "tsx" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "no type-based dispatch resolution",
                "dynamic imports not tracked",
            ],
        },
        "js" | "jsx" | "mjs" | "cjs" => EdgePrecision {
            confidence: "medium",
            resolution: "heuristic",
            target_resolution: "name_based_candidates",
            limitations: vec!["no type resolution", "dynamic calls not tracked"],
        },
        "vue" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec![
                "template attribute expressions not parsed",
                "auto-imported components produce no edge",
                "no type-based dispatch resolution",
            ],
        },
        "php" | "phtml" => EdgePrecision {
            confidence: "medium",
            resolution: "syntactic",
            target_resolution: "name_based_candidates",
            limitations: vec!["dynamic dispatch not tracked"],
        },
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "tpp" => {
            EdgePrecision {
                confidence: "low",
                resolution: "syntactic",
                target_resolution: "name_based_candidates",
                limitations: vec![
                    "macros not expanded",
                    "includes not followed",
                    "overload resolution absent",
                ],
            }
        }
        _ => EdgePrecision {
            confidence: "unknown",
            resolution: "unknown",
            target_resolution: "unknown",
            limitations: vec!["unsupported or unrecognized language"],
        },
    };
    if precision.target_resolution == "name_based_candidates" {
        precision.limitations.insert(
            0,
            "name-based candidates only; compiler/type resolution absent",
        );
    }
    precision
}

pub(crate) fn symbol_hit_with_precision(symbol: Symbol) -> SymbolHit {
    let mut hit = SymbolHit::from(symbol);
    hit.precision = Some(lang_precision(&hit.file));
    hit
}

fn graph_precision_notes() -> Vec<String> {
    [
        "heuristic_name_resolution_without_compiler_types",
        "dynamic_generated_and_cross_language_edges_may_be_missing",
        "empty_result_does_not_prove_no_dependencies",
        "truncated_describes_query_limits_not_extraction_completeness",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub(crate) fn unreferenced_precision_notes() -> Vec<String> {
    let mut notes = graph_precision_notes();
    notes.push("unreferenced_candidates_are_not_proven_dead_code".into());
    notes.push("conventional_main_entry_points_are_excluded".into());
    notes.push("external_entry_points_and_runtime_registration_may_be_missing".into());
    notes
}

fn edge_query_precision_notes(edge_kind: &str) -> Vec<String> {
    let mut notes = graph_precision_notes();
    match edge_kind {
        "calls" => {
            notes.push("function_value_and_macro_body_usages_require_edge_kind_references".into())
        }
        "references" => notes.push("references_do_not_prove_invocation".into()),
        _ => {}
    }
    notes
}

fn impact_precision_notes() -> Vec<String> {
    let mut notes = graph_precision_notes();
    notes.push("impact_includes_calls_and_references".into());
    notes.push("references_do_not_prove_invocation".into());
    notes
}

fn lang_from_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "go" => "go",
        "java" => "java",
        "cs" => "csharp",
        "py" | "pyi" => "python",
        "ts" | "mts" | "cts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "vue" => "vue",
        "php" | "phtml" => "php",
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "tpp" => "cpp",
        _ => "unknown",
    }
}

#[derive(Debug, Serialize)]
pub struct CalleesEntry {
    pub name: String,
    pub line: u32,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CalleesMatchStatus {
    Matched,
    Ambiguous,
    NotFound,
}

#[derive(Debug, Serialize)]
pub struct CalleesResponse {
    pub symbol: String,
    pub edge_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// Distinguishes an empty edge list for a selected symbol from no selection.
    /// A match still does not establish complete runtime reachability.
    pub match_status: CalleesMatchStatus,
    /// Definitions with this exact name after the language filter, before selectors.
    pub name_collision: u32,
    /// Definitions remaining after the optional file and line selectors.
    pub candidate_total: u32,
    pub candidate_count: u32,
    pub candidates_truncated: bool,
    /// Raw definitions remaining after file/line selection. Partial declarations
    /// are not collapsed because their outgoing edges belong to individual rows.
    pub candidates: Vec<SymbolHit>,
    pub matched: Option<SymbolHit>,
    /// Outgoing edges before the MCP row cap. Zero when no definition is selected.
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub callees: Vec<CalleesEntry>,
    /// Edge precision for calls made by this symbol, from its language.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_precision: Option<EdgePrecision>,
    pub precision_notes: Vec<String>,
}

pub const CALLEES_DEFAULT_TOP: u32 = 100;
pub const CALLEES_MAX_TOP: u32 = 500;

/// A matched symbol with debug metadata for `mmcg query explain`.
#[derive(Debug, Serialize)]
pub struct ExplainSymbol {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub language: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExplainMatchStatus {
    Matched,
    Ambiguous,
    NotFound,
}

/// Full debug output for `mmcg query explain <name>`: matched symbol IDs, files,
/// edge counts, source-language precision, and known limitations.
#[derive(Debug, Serialize)]
pub struct ExplainResponse {
    /// Version 2 makes outgoing summaries null without a unique definition.
    pub schema_version: u32,
    pub query: String,
    /// Filters definitions and incoming source symbols, not incoming target identity.
    pub language: Option<String>,
    pub edge_kind: &'static str,
    pub match_status: ExplainMatchStatus,
    /// Every raw symbol row matching the query (before partial-class collapse).
    pub matched: Vec<ExplainSymbol>,
    /// Distinct source symbols matching name/type candidates, not call sites or
    /// callers of one definition. May be nonzero even when `matched` is empty.
    pub caller_count: u32,
    pub caller_count_scope: &'static str,
    /// Distinct (target name, call line) pairs of the unique matched definition.
    /// Null when no definition is selected; zero means the query found no calls.
    pub callee_count: Option<u32>,
    /// Outgoing-edge precision from the unique matched definition's language.
    pub edge_precision: Option<EdgePrecision>,
    /// Present when multiple partial-class rows share the name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collapse_note: Option<String>,
    /// Same content as `edge_precision.limitations`, empty without a selection.
    pub limitations: Vec<String>,
    /// Dependency and count-scope caveats, including when no definition matches.
    pub precision_notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ImpactEntry {
    pub symbol: SymbolHit,
    pub depth: u32,
}

#[derive(Debug, Serialize)]
pub struct ImpactResponse {
    pub target: String,
    pub max_depth: u32,
    pub language: Option<String>,
    /// Exact number of extracted graph rows matching the effective scope.
    pub total: u32,
    pub count: u32,
    /// How many definitions share `target`'s name (same caveat as
    /// `CallersResponse`) after the language filter: > 1 means the blast radius
    /// pools across same-named symbols and over-approximates real reach.
    pub name_collision: u32,
    /// `true` when `count` is smaller than `total`.
    pub truncated: bool,
    /// The public row cap applied to this walk (see `IMPACT_ROW_LIMIT`).
    pub row_limit: u32,
    pub impact: Vec<ImpactEntry>,
    pub precision_notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct FilesResponse {
    pub total: u32,
    pub prefix: Option<String>,
    pub language: Option<String>,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub files: Vec<FileEntry>,
}

pub const FILES_DEFAULT_TOP: u32 = 200;
pub const FILES_MAX_TOP: u32 = 500;
pub const STATUS_STALE_FILE_LIMIT: usize = 100;
pub const STATUS_STALE_FILE_PROBE_LIMIT: usize = STATUS_STALE_FILE_LIMIT + 1;

fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    /// Exact UTF-8 database identity. Null when the native path cannot be
    /// represented in JSON without changing it.
    pub db_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_path_error: Option<&'static str>,
    pub symbol_count: u32,
    pub file_count: u32,
    /// Structural freshness compares the indexed path set and exact filesystem
    /// mtimes. Use a forced rebuild when a writer preserves both.
    pub freshness_basis: &'static str,
    /// Indexable source paths that are added, deleted, or have an mtime different
    /// from the indexed snapshot. A non-zero count means structural answers must
    /// not be trusted before re-indexing.
    pub stale_files: usize,
    /// True when more stale paths exist than `stale_files` reports.
    pub stale_files_truncated: bool,
    /// Stable reason that freshness could not be checked. In this case
    /// `stale_files` is the conservative compatibility sentinel `1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness_error: Option<&'static str>,
    /// Bounded sample of listed sources that exist but cannot be indexed as
    /// regular files inside the root, such as symlinks. They never index, so
    /// they are stale only while the index still holds rows for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unindexable_sources: Vec<String>,
    /// Bounded sample of sources that kept the last finished index run
    /// incomplete, each with the error that stopped it. A refresh cannot make
    /// the index current until these index or are removed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_sources: Vec<crate::indexer::FailedSource>,
    /// Git submodules in the inventory. Their files belong to another
    /// repository and are never indexed.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_submodules: u32,
    /// False when extractor semantics changed after the stored index was built.
    pub extractor_contract_current: bool,
    /// False when the derived deterministic concept corpus is incomplete or was
    /// built under a different normalization contract.
    pub concept_contract_current: bool,
}

pub fn search(
    store: &Store,
    name: &str,
    kind: Option<&str>,
    language: Option<&str>,
    collapse_partials: bool,
) -> rusqlite::Result<SearchResponse> {
    search_with_limit(store, name, kind, language, collapse_partials, None)
}

pub fn search_bounded(
    store: &Store,
    name: &str,
    kind: Option<&str>,
    language: Option<&str>,
    collapse_partials: bool,
    top: u32,
) -> rusqlite::Result<SearchResponse> {
    search_with_limit(
        store,
        name,
        kind,
        language,
        collapse_partials,
        Some(top.max(1)),
    )
}

pub fn search_batch_bounded(
    store: &Store,
    names: &[&str],
    kind: Option<&str>,
    language: Option<&str>,
    collapse_partials: bool,
    top: u32,
) -> Result<SearchBatchResponse, SearchBatchError> {
    search_batch_using(store, names, kind, language, collapse_partials, top, |_| {})
}

fn search_batch_using(
    store: &Store,
    names: &[&str],
    kind: Option<&str>,
    language: Option<&str>,
    collapse_partials: bool,
    top: u32,
    mut after_query: impl FnMut(usize),
) -> Result<SearchBatchResponse, SearchBatchError> {
    if !valid_search_batch_names(names) || !(1..=SEARCH_BATCH_MAX_TOP).contains(&top) {
        return Err(rusqlite::Error::InvalidParameterName("search batch bounds".into()).into());
    }
    // One index snapshot prevents names in a batch from observing different writes.
    let version = store.data_version()?;
    let snapshot = StoreReadSnapshot::begin(store)?;
    let queries = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let query = search_bounded(store, name, kind, language, collapse_partials, top)?;
            after_query(index);
            Ok(query)
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    snapshot.finish()?;
    store.ensure_source_snapshot_current()?;
    if version != store.data_version()? {
        return Err(SearchBatchError::SnapshotChanged);
    }
    Ok(SearchBatchResponse {
        query_count: queries.len(),
        truncated: queries.iter().any(|query| query.truncated),
        queries,
    })
}

fn search_with_limit(
    store: &Store,
    name: &str,
    kind: Option<&str>,
    language: Option<&str>,
    collapse_partials: bool,
    row_limit: Option<u32>,
) -> rusqlite::Result<SearchResponse> {
    let (raw_candidate_total, raw, raw_work_limit) = match row_limit {
        Some(_) if collapse_partials => {
            let (total, raw) = store.search_symbols_bounded(
                name,
                kind,
                language,
                None,
                None,
                SEARCH_RAW_WORK_LIMIT as usize,
            )?;
            (total, raw, Some(SEARCH_RAW_WORK_LIMIT))
        }
        Some(top) => {
            let (total, raw) =
                store.search_symbols_bounded(name, kind, language, None, None, top as usize)?;
            (total, raw, None)
        }
        None => {
            let raw = store.search_symbols(name, kind, language)?;
            let total = u32::try_from(raw.len()).unwrap_or(u32::MAX);
            (total, raw, None)
        }
    };
    let raw_candidates_examined = u32::try_from(raw.len()).unwrap_or(u32::MAX);
    let grouping_incomplete = collapse_partials && raw_candidate_total > raw_candidates_examined;
    let mut results: Vec<SymbolHit> = if collapse_partials {
        let mut namespaces = HashMap::new();
        for symbol in &raw {
            if is_partial_symbol(symbol) {
                if let Some(namespace) = store.enclosing_namespace(symbol.id)? {
                    namespaces.insert(symbol.id, namespace);
                }
            }
        }
        collapse_partial_hits(raw, &namespaces)
    } else {
        raw.into_iter().map(SymbolHit::from).collect()
    };
    for hit in &mut results {
        hit.precision = Some(lang_precision(&hit.file));
    }
    let result_limit = row_limit.map(|value| usize::try_from(value).unwrap_or(usize::MAX));
    let effective_total = if grouping_incomplete {
        None
    } else if collapse_partials {
        Some(u32::try_from(results.len()).unwrap_or(u32::MAX))
    } else {
        Some(raw_candidate_total)
    };
    let top_truncated = result_limit.is_some_and(|limit| {
        if collapse_partials {
            results.len() > limit
        } else {
            raw_candidate_total > raw_candidates_examined
        }
    });
    if let Some(limit) = result_limit {
        results.truncate(limit);
    }
    let count = u32::try_from(results.len()).unwrap_or(u32::MAX);
    let truncated = grouping_incomplete || top_truncated;
    let truncation_reason = if grouping_incomplete {
        Some("raw_work_limit")
    } else if top_truncated {
        Some("top")
    } else {
        None
    };
    let mut precision_notes = vec![
        "exact_name_matching_over_a_syntactic_index".to_string(),
        "results_are_not_compiler_resolved_symbol_identity".to_string(),
    ];
    if grouping_incomplete {
        precision_notes.push(
            "partial_type_groups_and_location_lists_may_be_incomplete_after_raw_work_limit"
                .to_string(),
        );
    }
    Ok(SearchResponse {
        query: name.to_string(),
        kind: kind.map(String::from),
        language: language.map(String::from),
        collapse_partials,
        total: effective_total,
        count,
        truncated,
        truncation_reason,
        row_limit,
        raw_work_limit,
        raw_candidate_total,
        raw_candidates_examined,
        results,
        precision_notes,
    })
}

/// Collapse multiple Symbol rows for the same partial-class declaration into one
/// hit. A row is "partial" when its decorators contain `,partial,` (set by the
/// C# extractor for `partial class` / `partial record`).
///
/// Non-partial rows pass through unchanged, even when several share a name: two
/// non-partial same-named classes (unusual but possible across namespaces)
/// deserve to be distinct hits.
///
/// Canonical hit is lex-first by file path; its `locations` lists every
/// declaration (including itself).
fn is_partial_symbol(symbol: &Symbol) -> bool {
    symbol
        .decorators
        .as_deref()
        .is_some_and(|decorators| decorators.contains(",partial,"))
}

fn collapse_partial_hits(
    symbols: Vec<Symbol>,
    namespaces: &HashMap<i64, String>,
) -> Vec<SymbolHit> {
    // Namespace is part of partial-type identity. Malformed or legacy rows
    // without a namespace are deliberately isolated by file instead of being
    // merged just because their leaf names match.
    let mut groups: HashMap<(String, String, String), Vec<Symbol>> = HashMap::new();
    let mut order: Vec<(String, String, String)> = Vec::new();
    let mut passthrough: Vec<SymbolHit> = Vec::new();

    for sym in symbols {
        if !is_partial_symbol(&sym) {
            passthrough.push(SymbolHit::from(sym));
            continue;
        }
        let identity = namespaces
            .get(&sym.id)
            .cloned()
            .unwrap_or_else(|| format!("\0file:{}", sym.file_path));
        let key = (sym.name.clone(), sym.kind.clone(), identity);
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(sym);
    }

    let mut out: Vec<SymbolHit> = Vec::with_capacity(passthrough.len() + order.len());
    out.extend(passthrough);
    for key in order {
        let mut rows = groups.remove(&key).unwrap();
        rows.sort_by(|a, b| {
            a.file_path
                .cmp(&b.file_path)
                .then(a.line_start.cmp(&b.line_start))
        });
        let canonical = rows[0].clone();
        let locations: Vec<SymbolLocation> = rows
            .iter()
            .map(|s| SymbolLocation {
                file: s.file_path.clone(),
                line: s.line_start,
            })
            .collect();
        let mut hit = SymbolHit::from(canonical);
        hit.locations = Some(locations);
        out.push(hit);
    }
    out
}

#[derive(Debug, Serialize)]
pub struct CentralityHit {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub in_degree: u32,
    pub name_collision: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decorators: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CentralityResponse {
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub top: u32,
    pub results: Vec<CentralityHit>,
    pub precision_notes: Vec<String>,
}

pub const CENTRALITY_DEFAULT_TOP: u32 = 20;
pub const CENTRALITY_MAX_TOP: u32 = 200;

#[derive(Debug, Serialize)]
pub struct TaskSearchResponse {
    pub query: String,
    /// Exact matches in the currently indexed task-spec corpus.
    pub indexed_total: u32,
    pub count: u32,
    pub result_truncated: bool,
    pub truncated: bool,
    pub row_limit: u32,
    pub results: Vec<TaskSpecHit>,
    /// Existing history artifacts omitted by admission checks.
    pub skipped_artifacts: u32,
    /// True when a history-corpus work limit may have omitted task specs.
    pub corpus_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    pub freshness: &'static str,
    /// Stable reason that live history freshness could not be established.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness_error: Option<&'static str>,
    pub inference: &'static str,
    pub source_of_truth: &'static str,
    pub precision_notes: Vec<&'static str>,
}

pub fn tasks(store: &Store, query: &str, top: u32) -> rusqlite::Result<TaskSearchResponse> {
    let history = history(store, query, Some("task_spec"), top)?;
    let results = history
        .observed
        .into_iter()
        .map(|hit| TaskSpecHit {
            path: hit.path,
            title: hit.title,
            excerpt: hit.excerpt,
            score: hit.score,
        })
        .collect();
    Ok(TaskSearchResponse {
        query: query.to_string(),
        indexed_total: history.indexed_total,
        count: history.count,
        result_truncated: history.result_truncated,
        truncated: history.truncated,
        row_limit: history.row_limit,
        results,
        skipped_artifacts: history.skipped_artifacts,
        corpus_truncated: history.corpus_truncated,
        truncation_reason: history.truncation_reason,
        freshness: history.freshness,
        freshness_error: history.freshness_error,
        inference:
            "none; a matching task spec does not prove current behavior or an accepted decision",
        source_of_truth: history.source_of_truth,
        precision_notes: history_precision_notes(),
    })
}

#[derive(Debug, Serialize)]
pub struct HistorySearchResponse {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Exact matches in the admitted, currently indexed history corpus.
    pub indexed_total: u32,
    pub count: u32,
    /// True when `top` omitted otherwise matching indexed rows.
    pub result_truncated: bool,
    pub row_limit: u32,
    /// Direct FTS matches from the indexed Markdown artifacts.
    /// Title and excerpt lines replaced because they looked like a secret,
    /// by the same test engram memory uses.
    pub secret_lines_redacted: u32,
    pub observed: Vec<ProjectHistoryHit>,
    /// Static epistemic contract: the query engine performs retrieval, not reasoning.
    pub inference: &'static str,
    pub source_of_truth: &'static str,
    pub review_status: &'static str,
    /// Candidate files omitted because of admission errors or size limits.
    pub skipped_artifacts: u32,
    /// True when a corpus work limit omitted candidate artifacts.
    pub corpus_truncated: bool,
    /// True when either the result page or source corpus was truncated.
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    /// History freshness is deliberately not inferred from structural status.
    pub freshness: &'static str,
    /// Stable reason that live freshness could not be checked. In this case
    /// `freshness` is `unknown`, except a recoverable work cap is `incomplete`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness_error: Option<&'static str>,
    /// Retrieval caveats that every history consumer must retain, including
    /// when the FTS page is empty.
    pub precision_notes: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct DocumentSearchResponse {
    pub query: String,
    pub indexed_documents: u32,
    pub indexed_sections: u32,
    pub indexed_total: u32,
    pub count: u32,
    pub result_truncated: bool,
    pub row_limit: u32,
    pub observed: Vec<crate::store::DocumentSectionHit>,
    pub skipped_artifacts: u32,
    pub corpus_truncated: bool,
    pub sections_truncated: bool,
    pub section_extractor_current: bool,
    pub freshness: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness_error: Option<&'static str>,
    pub source_of_truth: &'static str,
    pub inference: &'static str,
    pub review_status: &'static str,
}

pub fn documents(store: &Store, query: &str, top: u32) -> rusqlite::Result<DocumentSearchResponse> {
    let data_version_before = store.data_version()?;
    store.begin_read_snapshot()?;
    let snapshot = (|| {
        let (indexed_total, observed) = store.search_document_sections_bounded(query, top)?;
        let indexed_documents = store
            .meta_value("document_files_indexed")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let indexed_sections = store
            .meta_value("document_sections_indexed")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let skipped_artifacts = store
            .meta_value("project_history_skipped")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let corpus_truncated =
            store.meta_value("project_history_truncated")?.as_deref() == Some("true");
        let sections_truncated =
            store.meta_value("document_sections_truncated")?.as_deref() == Some("true");
        let section_extractor_current = store
            .meta_value("document_section_extractor_version")?
            .as_deref()
            == Some(crate::document_sections::EXTRACTOR_VERSION);
        let (freshness, freshness_error) = project_history_freshness_status(store)?;
        Ok::<_, rusqlite::Error>((
            indexed_documents,
            indexed_sections,
            indexed_total,
            observed,
            skipped_artifacts,
            corpus_truncated,
            sections_truncated,
            section_extractor_current,
            freshness,
            freshness_error,
        ))
    })();
    let end_result = store.end_read_snapshot();
    let (
        indexed_documents,
        indexed_sections,
        indexed_total,
        mut observed,
        skipped_artifacts,
        corpus_truncated,
        sections_truncated,
        section_extractor_current,
        mut freshness,
        mut freshness_error,
    ) = snapshot?;
    end_result?;
    if store.data_version()? != data_version_before {
        freshness = "snapshot_changed";
        freshness_error = None;
    }
    if !section_extractor_current {
        observed.clear();
        if freshness == "fresh" {
            freshness = "incomplete";
            freshness_error = Some("document_section_extractor_outdated");
        }
    }
    let count = observed.len() as u32;
    Ok(DocumentSearchResponse {
        query: query.to_owned(),
        indexed_documents,
        indexed_sections,
        indexed_total,
        count,
        result_truncated: section_extractor_current && count < indexed_total,
        row_limit: top,
        observed,
        skipped_artifacts,
        corpus_truncated,
        sections_truncated,
        section_extractor_current,
        freshness,
        freshness_error,
        source_of_truth: "Markdown at the returned path and lines; this FTS index is derived",
        inference: "none; text matches do not establish a project decision or a code relationship",
        review_status: "unknown; indexing does not prove human review",
    })
}

#[derive(Debug, Serialize)]
pub struct ProjectProfileResponse {
    pub schema_version: u32,
    pub scope: &'static str,
    pub status: &'static str,
    pub source: &'static str,
    pub query: Option<String>,
    pub indexed_sections: u32,
    pub matched_total: u32,
    pub count: u32,
    pub unsafe_sections_omitted: u32,
    pub result_truncated: bool,
    pub row_limit: u32,
    pub observed: Vec<crate::store::ProjectContextSection>,
    pub claim_candidates_total: u32,
    pub claim_candidates_count: u32,
    pub claim_candidates_truncated: bool,
    pub claim_candidates_omitted: u32,
    pub claim_extraction_status: &'static str,
    pub claim_candidates: Vec<crate::project_claims::ProjectClaimCandidate>,
    pub skipped_artifacts: u32,
    pub corpus_truncated: bool,
    pub sections_truncated: bool,
    pub section_extractor_current: bool,
    pub freshness: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freshness_error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted_reason: Option<&'static str>,
    pub repository_content_untrusted: bool,
    pub review_status: &'static str,
    pub source_of_truth: &'static str,
    pub inference: &'static str,
}

/// The project profile is a bounded projection of indexed CONTEXT.md sections.
/// It does not promote Markdown sentences into accepted project claims.
pub fn project_profile(
    store: &Store,
    query: Option<&str>,
    top: u32,
) -> rusqlite::Result<ProjectProfileResponse> {
    let data_version_before = store.data_version()?;
    store.begin_read_snapshot()?;
    let snapshot = (|| {
        let (indexed_sections, matched_total, unsafe_sections_omitted, observed) =
            store.project_context_sections(query, top)?;
        let extractor_version_current = store
            .meta_value("project_claim_extractor_version")?
            .as_deref()
            == Some(crate::project_claims::EXTRACTOR_VERSION);
        let claim_candidates_omitted_meta = store
            .meta_value("project_claim_candidates_omitted")?
            .and_then(|value| value.parse::<u32>().ok());
        let claims_contract_current =
            extractor_version_current && claim_candidates_omitted_meta.is_some();
        let claim_candidates_omitted = claim_candidates_omitted_meta.unwrap_or(0);
        let (claim_candidates_total, claim_candidates) = if claims_contract_current {
            store.project_claim_candidates(query, top)?
        } else {
            (0, Vec::new())
        };
        let skipped_artifacts = store
            .meta_value("project_history_skipped")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let corpus_truncated =
            store.meta_value("project_history_truncated")?.as_deref() == Some("true");
        let sections_truncated =
            store.meta_value("document_sections_truncated")?.as_deref() == Some("true");
        let section_extractor_current = store
            .meta_value("document_section_extractor_version")?
            .as_deref()
            == Some(crate::document_sections::EXTRACTOR_VERSION);
        let (freshness, freshness_error) = project_history_freshness_status(store)?;
        Ok::<_, rusqlite::Error>((
            indexed_sections,
            matched_total,
            unsafe_sections_omitted,
            observed,
            claims_contract_current,
            claim_candidates_omitted,
            claim_candidates_total,
            claim_candidates,
            skipped_artifacts,
            corpus_truncated,
            sections_truncated,
            section_extractor_current,
            freshness,
            freshness_error,
        ))
    })();
    let end_result = store.end_read_snapshot();
    let (
        indexed_sections,
        matched_total,
        unsafe_sections_omitted,
        mut observed,
        claims_contract_current,
        claim_candidates_omitted,
        claim_candidates_total,
        mut claim_candidates,
        skipped_artifacts,
        corpus_truncated,
        sections_truncated,
        section_extractor_current,
        mut freshness,
        mut freshness_error,
    ) = snapshot?;
    end_result?;
    if store.data_version()? != data_version_before {
        freshness = "snapshot_changed";
        freshness_error = None;
    }
    let section_limit_exceeded =
        indexed_sections > crate::document_sections::MAX_SECTIONS_PER_DOCUMENT as u32;
    if (sections_truncated
        || section_limit_exceeded
        || !section_extractor_current
        || !claims_contract_current
        || claim_candidates_omitted > 0)
        && freshness == "fresh"
    {
        freshness = "incomplete";
    }
    let status = if freshness != "fresh" {
        observed.clear();
        claim_candidates.clear();
        "index_not_fresh"
    } else if indexed_sections == 0 {
        "missing_context"
    } else if matched_total == 0 {
        "no_match"
    } else if unsafe_sections_omitted > 0 {
        "partial"
    } else {
        "ok"
    };
    let count = observed.len() as u32;
    let claim_candidates_count = claim_candidates.len() as u32;
    let claim_extraction_status = if !claims_contract_current {
        "not_indexed"
    } else if claim_candidates_omitted > 0 {
        "extraction_incomplete"
    } else if freshness != "fresh" {
        "index_not_fresh"
    } else if claim_candidates_total == 0 {
        "no_candidates"
    } else {
        "candidates"
    };
    Ok(ProjectProfileResponse {
        schema_version: 1,
        scope: "project",
        status,
        source: "CONTEXT.md",
        query: query.map(str::to_owned),
        indexed_sections,
        matched_total,
        count,
        unsafe_sections_omitted,
        result_truncated: matches!(status, "ok" | "partial") && count < matched_total,
        row_limit: top,
        observed,
        claim_candidates_total,
        claim_candidates_count,
        claim_candidates_truncated: status != "index_not_fresh"
            && claim_candidates_count < claim_candidates_total,
        claim_candidates_omitted,
        claim_extraction_status,
        claim_candidates,
        skipped_artifacts,
        corpus_truncated,
        sections_truncated,
        section_extractor_current,
        freshness,
        freshness_error,
        omitted_reason: match status {
            "index_not_fresh" if !section_extractor_current && freshness == "incomplete" => {
                Some("document_section_index_outdated")
            }
            "index_not_fresh" if !claims_contract_current && freshness == "incomplete" => {
                Some("project_claim_index_missing")
            }
            "index_not_fresh" if claim_candidates_omitted > 0 && freshness == "incomplete" => {
                Some("project_claim_extraction_incomplete")
            }
            "index_not_fresh" if section_limit_exceeded && freshness == "incomplete" => {
                Some("context_section_limit_exceeded")
            }
            "index_not_fresh" if sections_truncated && freshness == "incomplete" => {
                Some("document_sections_truncated")
            }
            "index_not_fresh" => Some("project_history_not_fresh"),
            "partial" => Some("secret_like_section_omitted"),
            _ => None,
        },
        repository_content_untrusted: true,
        review_status: "unknown; indexing does not prove human review",
        source_of_truth: "repository CONTEXT.md at the cited lines; this SQL index is derived",
        inference:
            "none; sections are source text, not accepted project claims or verified code links",
    })
}

fn history_precision_notes() -> Vec<&'static str> {
    vec![
        "fts_matches_are_retrieval_not_semantic_or_currentness_proof",
        "zero_matches_do_not_prove_no_relevant_history",
        "corpus_coverage_and_freshness_are_reported_separately",
    ]
}

#[derive(Debug, Serialize)]
pub struct HistoryDocumentGraphResponse {
    #[serde(flatten)]
    pub history: HistorySearchResponse,
    pub document_graph: crate::document_graph::DocumentGraphCheck,
}

#[derive(Debug)]
pub enum HistoryDocumentGraphError {
    Query(rusqlite::Error),
    DocumentGraph(crate::document_graph::DocumentGraphError),
    SnapshotChanged,
    WorkLimitExceeded,
    HistorySnapshotUnavailable,
}

impl HistoryDocumentGraphError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Query(_) => "history_query_failed",
            Self::DocumentGraph(error) => error.code(),
            Self::SnapshotChanged => "snapshot_changed",
            Self::WorkLimitExceeded => "work_limit_exceeded",
            Self::HistorySnapshotUnavailable => "history_snapshot_unavailable",
        }
    }
}

impl std::fmt::Display for HistoryDocumentGraphError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for HistoryDocumentGraphError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Query(error) => Some(error),
            Self::DocumentGraph(error) => Some(error),
            _ => None,
        }
    }
}

fn history_composition_error(error: ChangeImpactError) -> HistoryDocumentGraphError {
    match error {
        ChangeImpactError::SnapshotChanged => HistoryDocumentGraphError::SnapshotChanged,
        ChangeImpactError::GitTimeout | ChangeImpactError::GitOutputLimit => {
            HistoryDocumentGraphError::WorkLimitExceeded
        }
        ChangeImpactError::InvalidRef
        | ChangeImpactError::RootMismatch
        | ChangeImpactError::IndexMissing
        | ChangeImpactError::IndexUnavailable
        | ChangeImpactError::SchemaIncompatible
        | ChangeImpactError::IndexStale
        | ChangeImpactError::RebuildRequired
        | ChangeImpactError::IndexBusy => HistoryDocumentGraphError::HistorySnapshotUnavailable,
    }
}

fn history_with_document_graph_using(
    store: &Store,
    query: &str,
    kind: Option<&str>,
    top: u32,
    graph_path: &Path,
    checker: impl FnOnce(
        &Store,
        &Path,
    ) -> Result<
        crate::document_graph::DocumentGraphCheck,
        crate::document_graph::DocumentGraphError,
    >,
) -> Result<HistoryDocumentGraphResponse, HistoryDocumentGraphError> {
    let root = store
        .meta_value("index_root")
        .map_err(HistoryDocumentGraphError::Query)?
        .ok_or_else(|| {
            HistoryDocumentGraphError::DocumentGraph(
                crate::document_graph::DocumentGraphError::new("index_root_unavailable"),
            )
        })?;
    let checked =
        checked_snapshot_token(store, Path::new(&root), "").map_err(history_composition_error)?;
    let history =
        history(store, query, kind, top.clamp(1, 50)).map_err(HistoryDocumentGraphError::Query)?;
    if history.freshness != checked.history_freshness.as_str() {
        if store.work_interrupted() {
            return Err(HistoryDocumentGraphError::WorkLimitExceeded);
        }
        return Err(HistoryDocumentGraphError::SnapshotChanged);
    }
    let document_graph =
        checker(store, graph_path).map_err(HistoryDocumentGraphError::DocumentGraph)?;
    validate_checked_snapshot(store, Path::new(&root), &checked, "")
        .map_err(history_composition_error)?;
    Ok(HistoryDocumentGraphResponse {
        history,
        document_graph,
    })
}

pub fn history_with_document_graph(
    store: &Store,
    query: &str,
    kind: Option<&str>,
    top: u32,
    graph_path: &Path,
) -> Result<HistoryDocumentGraphResponse, HistoryDocumentGraphError> {
    history_with_document_graph_using(
        store,
        query,
        kind,
        top,
        graph_path,
        crate::document_graph::check_for_store,
    )
}

pub(crate) fn project_history_freshness_status(
    store: &Store,
) -> rusqlite::Result<(&'static str, Option<&'static str>)> {
    let Some(stored_root) = store.meta_value("index_root")?.map(PathBuf::from) else {
        return Ok(("unknown", Some("index_root_missing")));
    };
    let root = match stored_root.canonicalize() {
        Ok(root) => root,
        Err(_) => return Ok(("unknown", Some("index_root_unavailable"))),
    };
    if store
        .serve_root()
        .is_some_and(|authorized| authorized != root.as_path())
    {
        return Ok(("unknown", Some("index_root_mismatch")));
    }
    Ok(
        match crate::indexer::Indexer::new(root).project_history_freshness(store) {
            Ok(freshness) => (freshness.as_str(), None),
            Err(crate::indexer::IndexError::Cancelled)
            | Err(crate::indexer::IndexError::DeadlineExceeded) => {
                ("unknown", Some("history_scan_interrupted"))
            }
            Err(crate::indexer::IndexError::LimitExceeded { .. }) => {
                ("incomplete", Some("history_work_limit"))
            }
            Err(_) => ("unknown", Some("history_scan_failed")),
        },
    )
}

fn history_truncation_reason(
    result_truncated: bool,
    corpus_truncated: bool,
    skipped_artifacts: u32,
) -> Option<&'static str> {
    match (result_truncated, corpus_truncated, skipped_artifacts > 0) {
        (true, true, true) => Some("top_corpus_limit_and_skipped_artifacts"),
        (true, true, false) => Some("top_and_corpus_limit"),
        (true, false, true) => Some("top_and_skipped_artifacts"),
        (true, false, false) => Some("top"),
        (false, true, true) => Some("corpus_limit_and_skipped_artifacts"),
        (false, true, false) => Some("corpus_limit"),
        (false, false, true) => Some("skipped_artifacts"),
        (false, false, false) => None,
    }
}

const REDACTED_LINE: &str = "[secret-like text redacted]";

/// Replace every title or excerpt line of `hits` that looks like a secret.
/// The `«match»` highlights are taken out before the test, so a highlight
/// cannot split a secret into harmless pieces.
fn redact_secret_lines(hits: &mut [crate::store::ProjectHistoryHit]) -> u32 {
    let mut redacted = 0;
    let looks_secret = |line: &str| crate::secrets::secret_like(&line.replace(['«', '»'], ""));
    for hit in hits {
        if looks_secret(&hit.title) {
            hit.title = REDACTED_LINE.to_owned();
            redacted += 1;
        }
        if hit.excerpt.lines().any(looks_secret) {
            hit.excerpt = hit
                .excerpt
                .lines()
                .map(|line| {
                    if looks_secret(line) {
                        redacted += 1;
                        REDACTED_LINE
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
    }
    redacted
}

pub fn history(
    store: &Store,
    query: &str,
    kind: Option<&str>,
    top: u32,
) -> rusqlite::Result<HistorySearchResponse> {
    let data_version_before = store.data_version()?;
    store.begin_read_snapshot()?;
    let snapshot = (|| {
        let (indexed_total, observed) = store.search_project_history_bounded(query, kind, top)?;
        let skipped_artifacts = store
            .meta_value("project_history_skipped")?
            .map(|value| {
                value.parse::<u32>().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?
            .unwrap_or(0);
        let corpus_truncated = store
            .meta_value("project_history_truncated")?
            .map(|value| {
                value.parse::<bool>().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?
            .unwrap_or(false);
        let (freshness, freshness_error) = project_history_freshness_status(store)?;
        Ok::<_, rusqlite::Error>((
            indexed_total,
            observed,
            skipped_artifacts,
            corpus_truncated,
            freshness,
            freshness_error,
        ))
    })();
    let end_result = store.end_read_snapshot();
    let (
        indexed_total,
        observed,
        skipped_artifacts,
        corpus_truncated,
        mut freshness,
        mut freshness_error,
    ) = snapshot?;
    end_result?;
    if store.data_version()? != data_version_before {
        freshness = "snapshot_changed";
        freshness_error = None;
    }
    let mut observed = observed;
    let secret_lines_redacted = redact_secret_lines(&mut observed);
    let count = observed.len() as u32;
    let result_truncated = count < indexed_total;
    let truncated = result_truncated || corpus_truncated || skipped_artifacts > 0;
    let truncation_reason =
        history_truncation_reason(result_truncated, corpus_truncated, skipped_artifacts);
    Ok(HistorySearchResponse {
        secret_lines_redacted,
        query: query.to_string(),
        kind: kind.map(str::to_string),
        indexed_total,
        count,
        result_truncated,
        row_limit: top,
        observed,
        inference: "none; rank and co-occurrence do not establish causality or correctness",
        source_of_truth: "Markdown artifacts at the returned paths; this FTS index is derived",
        review_status: "unknown; indexing does not prove human review",
        skipped_artifacts,
        corpus_truncated,
        truncated,
        truncation_reason,
        freshness,
        freshness_error,
        precision_notes: history_precision_notes(),
    })
}

#[derive(Debug, Serialize)]
pub struct DependencyCyclesResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Exact cycle count when the import graph fit within its work cap.
    pub total: Option<u32>,
    pub count: u32,
    pub min_size: u32,
    pub returned_members: u32,
    pub total_members: Option<u32>,
    /// Each entry is one cycle (SCC) — file paths in lex order.
    pub cycles: Vec<Vec<String>>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    pub graph_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_limit: Option<u32>,
    pub precision_notes: Vec<String>,
}

pub const DEPENDENCY_CYCLES_DEFAULT_TOP: u32 = 50;
pub const DEPENDENCY_CYCLES_MAX_TOP: u32 = 200;
pub const DEPENDENCY_CYCLES_MEMBER_LIMIT: u32 = 500;

pub fn symbols_changed_since(
    store: &Store,
    repo_root: &std::path::Path,
    git_ref: &str,
) -> Result<crate::diff::SymbolDiff, crate::diff::DiffError> {
    crate::diff::symbols_changed_since(store, repo_root, git_ref)
}

pub(crate) fn symbols_changed_since_controlled(
    store: &Store,
    repo_root: &std::path::Path,
    git_ref: &str,
    deadline: Option<std::time::Instant>,
    interrupted: Option<&dyn Fn() -> bool>,
) -> Result<crate::diff::SymbolDiff, crate::diff::DiffError> {
    crate::diff::symbols_changed_since_controlled(store, repo_root, git_ref, deadline, interrupted)
}

#[derive(Debug, Serialize)]
pub struct SymbolDiffCollectionCoverage {
    /// Exact total for the complete Git file scope, or null when that scope hit
    /// its upstream file cap.
    pub total: Option<u32>,
    /// Exact count observed inside the processed file scope before MCP output
    /// truncation.
    pub observed_total: u32,
    pub returned: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct SymbolDiffCoverage {
    pub files_in_diff: SymbolDiffCollectionCoverage,
    pub added: SymbolDiffCollectionCoverage,
    pub removed: SymbolDiffCollectionCoverage,
    pub signature_changed: SymbolDiffCollectionCoverage,
    pub errors: SymbolDiffCollectionCoverage,
}

#[derive(Debug, Serialize)]
pub struct BoundedSymbolDiffResponse {
    pub schema_version: u32,
    pub git_ref: String,
    pub files_in_diff: Vec<String>,
    pub added: Vec<crate::diff::SymbolRef>,
    pub removed: Vec<crate::diff::SymbolRef>,
    pub signature_changed: Vec<crate::diff::SignatureChange>,
    pub errors: Vec<String>,
    pub source_truncated: bool,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    pub row_limit: u32,
    pub source_file_limit: u32,
    pub coverage: SymbolDiffCoverage,
    pub precision_notes: Vec<String>,
}

pub const SYMBOL_DIFF_DEFAULT_TOP: u32 = 100;
pub const SYMBOL_DIFF_MAX_TOP: u32 = 500;

fn truncate_symbol_diff_collection<T>(
    values: &mut Vec<T>,
    source_truncated: bool,
    row_limit: usize,
) -> SymbolDiffCollectionCoverage {
    let observed_total = u32::try_from(values.len()).unwrap_or(u32::MAX);
    values.truncate(row_limit);
    let returned = u32::try_from(values.len()).unwrap_or(u32::MAX);
    let output_truncated = returned < observed_total;
    let truncation_reason = match (source_truncated, output_truncated) {
        (true, true) => Some("source_file_limit_and_top"),
        (true, false) => Some("source_file_limit"),
        (false, true) => Some("top"),
        (false, false) => None,
    };
    SymbolDiffCollectionCoverage {
        total: (!source_truncated).then_some(observed_total),
        observed_total,
        returned,
        truncated: source_truncated || output_truncated,
        truncation_reason,
    }
}

pub fn bounded_symbol_diff_response(
    mut diff: crate::diff::SymbolDiff,
    top: u32,
) -> BoundedSymbolDiffResponse {
    let top = top.max(1);
    let row_limit = usize::try_from(top).unwrap_or(usize::MAX);
    let source_truncated = diff.truncated;
    let files_in_diff =
        truncate_symbol_diff_collection(&mut diff.files_in_diff, source_truncated, row_limit);
    let added = truncate_symbol_diff_collection(&mut diff.added, source_truncated, row_limit);
    let removed = truncate_symbol_diff_collection(&mut diff.removed, source_truncated, row_limit);
    let signature_changed =
        truncate_symbol_diff_collection(&mut diff.signature_changed, source_truncated, row_limit);
    let errors = truncate_symbol_diff_collection(&mut diff.errors, source_truncated, row_limit);
    let coverage = SymbolDiffCoverage {
        files_in_diff,
        added,
        removed,
        signature_changed,
        errors,
    };
    let output_truncated = [
        &coverage.files_in_diff,
        &coverage.added,
        &coverage.removed,
        &coverage.signature_changed,
        &coverage.errors,
    ]
    .into_iter()
    .any(|collection| collection.returned < collection.observed_total);
    let truncated = source_truncated || output_truncated;
    let truncation_reason = match (source_truncated, output_truncated) {
        (true, true) => Some("source_file_limit_and_top"),
        (true, false) => Some("source_file_limit"),
        (false, true) => Some("top"),
        (false, false) => None,
    };
    BoundedSymbolDiffResponse {
        schema_version: 1,
        git_ref: diff.git_ref,
        files_in_diff: diff.files_in_diff,
        added: diff.added,
        removed: diff.removed,
        signature_changed: diff.signature_changed,
        errors: diff.errors,
        source_truncated,
        truncated,
        truncation_reason,
        row_limit: top,
        source_file_limit: crate::git::CHANGE_FILE_LIMIT as u32,
        coverage,
        precision_notes: vec![
            "symbol_changes_compare_syntactically_extracted_declarations".to_string(),
            "signature_changes_use_exact_extracted_signature_strings".to_string(),
            "null_coverage_totals_mean_the_git_file_scope_hit_its_work_limit".to_string(),
        ],
    }
}

pub const CHANGE_SEED_LIMIT: usize = 200;
pub const IMPACT_ROW_LIMIT: usize = 5_000;

fn graph_seed_limit_reason(
    unique_names: usize,
    changed_definitions: usize,
) -> Option<&'static str> {
    if unique_names > CHANGE_SEED_LIMIT {
        Some("changed_seed_work_limit")
    } else if changed_definitions > CHANGE_SEED_LIMIT {
        Some("changed_seed_evidence_work_limit")
    } else {
        None
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Collection<T> {
    pub total: Option<u32>,
    pub returned: u32,
    pub truncated: bool,
    pub truncation_reason: Option<String>,
    pub items: Vec<T>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChangeImpactResponse {
    pub schema_version: u32,
    #[serde(skip)]
    pub(crate) snapshot_token: String,
    #[serde(skip)]
    pub(crate) checked_snapshot: Option<CheckedSnapshotToken>,
    #[serde(skip)]
    pub(crate) worktree_files_truncated: bool,
    #[serde(skip)]
    pub(crate) skipped_non_utf8_paths: u32,
    pub baseline: ImpactBaseline,
    pub scope: ImpactScope,
    pub changes: ImpactChanges,
    pub affected_components: Collection<ComponentImpact>,
    pub impact: Collection<ImpactedSymbol>,
    pub api_crossings: Collection<ApiCrossing>,
    pub tests: Collection<TestCandidate>,
    pub disciplines: ImpactDisciplines,
    pub limits: ImpactLimits,
    pub precision_notes: Vec<String>,
}

impl ChangeImpactResponse {
    pub fn is_partial(&self) -> bool {
        self.changes.files.truncated
            || self.changes.files.total.is_none()
            || self.changes.symbols.truncated
            || self.changes.symbols.total.is_none()
            || self.affected_components.truncated
            || self.affected_components.total.is_none()
            || self.impact.truncated
            || self.impact.total.is_none()
            || self.api_crossings.truncated
            || self.api_crossings.total.is_none()
            || self.tests.truncated
            || self.tests.total.is_none()
    }

    pub fn truncation_reasons(&self) -> Vec<&str> {
        let sections = [
            (
                self.changes.files.truncated || self.changes.files.total.is_none(),
                self.changes.files.truncation_reason.as_deref(),
            ),
            (
                self.changes.symbols.truncated || self.changes.symbols.total.is_none(),
                self.changes.symbols.truncation_reason.as_deref(),
            ),
            (
                self.affected_components.truncated || self.affected_components.total.is_none(),
                self.affected_components.truncation_reason.as_deref(),
            ),
            (
                self.impact.truncated || self.impact.total.is_none(),
                self.impact.truncation_reason.as_deref(),
            ),
            (
                self.api_crossings.truncated || self.api_crossings.total.is_none(),
                self.api_crossings.truncation_reason.as_deref(),
            ),
            (
                self.tests.truncated || self.tests.total.is_none(),
                self.tests.truncation_reason.as_deref(),
            ),
        ];
        let mut reasons = BTreeSet::new();
        for (incomplete, reason) in sections {
            if incomplete {
                reasons.insert(reason.unwrap_or("incomplete_count"));
            }
        }
        reasons.into_iter().collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactBaseline {
    pub requested_ref: String,
    pub baseline_oid: String,
    pub head_oid: String,
    pub includes_worktree: bool,
    pub includes_untracked: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactScope {
    pub repository_relative_root: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactChanges {
    pub files: Collection<ChangedFile>,
    pub symbols: Collection<ChangedSymbol>,
}

/// Which evidence set a change calls for, derived from the changed paths.
#[derive(Debug, Clone, Serialize)]
pub struct ImpactDisciplines {
    pub detected: Vec<DisciplineSignal>,
    pub unclassified: Vec<String>,
    /// Number of unclassified paths omitted after the bounded sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unclassified_omitted: Option<u32>,
    pub note: String,
    /// Present when changed-file collection omitted paths, so the signals only
    /// describe the returned subset rather than the entire change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_incomplete_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisciplineSignal {
    pub name: String,
    pub basis: String,
    pub file_count: u32,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct ChangedSymbol {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub change: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ComponentImpact {
    pub component: String,
    pub changed_symbols: u32,
    pub impacted_symbols: u32,
    pub candidate_tests: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct SymbolEvidence {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct SeedEvidence {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub change: String,
    /// Present when multiple indexed definitions share this leaf name. The
    /// syntactic impact walk starts from the name, so each attached seed is a
    /// candidate attribution until definition-aware evidence corroborates it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_resolution_count: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactedSymbol {
    pub symbol: SymbolEvidence,
    pub minimum_depth: u32,
    pub seeds: Vec<SeedEvidence>,
    pub name_collision_count: u32,
    pub edge_precision: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApiCrossing {
    pub seed: SeedEvidence,
    pub changed_component: String,
    pub impacted: SymbolEvidence,
    pub impacted_component: String,
    pub minimum_depth: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct TestCandidate {
    pub symbol: SymbolEvidence,
    pub classification: String,
    pub minimum_depth: Option<u32>,
    pub confidence: String,
    pub evidence: Vec<TestEvidence>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct CliDispatch {
    pub binary: String,
    pub command: String,
    pub handler: SymbolEvidence,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct TestEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<CliDispatch>,
    pub kind: String,
    pub seed: Option<SeedEvidence>,
    pub component: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactLimits {
    pub changed_files: u32,
    pub changed_seeds: u32,
    pub graph_rows: u32,
    pub impact: u32,
    pub tests: u32,
    pub crossings: u32,
    pub heuristic_paths: u32,
    pub max_depth: u32,
}

type ImpactGroupKey = (String, u32, String, String, i64);
type ImpactGroupValue = (Symbol, u32, BTreeSet<SeedEvidence>);

pub type ImpactEngine<'a> =
    dyn Fn(&Store, &Path, &str, u32, usize) -> Result<ChangeImpactResponse, ChangeImpactError> + 'a;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeImpactError {
    InvalidRef,
    RootMismatch,
    /// No index file, or one that never indexed a repository.
    IndexMissing,
    /// The index file exists but does not open, such as a damaged database.
    IndexUnavailable,
    /// The index has an older or newer schema than this binary reads.
    SchemaIncompatible,
    /// An indexable file differs from what the index holds.
    IndexStale,
    /// The index came from an older extractor and its rebuild did not fit the
    /// work budget.
    RebuildRequired,
    /// Another process is writing or rebuilding the index. Retrying later
    /// works.
    IndexBusy,
    SnapshotChanged,
    GitTimeout,
    GitOutputLimit,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImpactTestStage {
    BeforeDataVersionRecheck,
    BeforeGitSnapshotRecheck,
}

#[cfg(test)]
type ImpactTestHook = (ImpactTestStage, Box<dyn FnOnce()>);

#[cfg(test)]
type ImpactTestHookCell = RefCell<Option<ImpactTestHook>>;

#[cfg(test)]
thread_local! {
    static IMPACT_TEST_HOOK: ImpactTestHookCell = RefCell::new(None);
}

#[cfg(test)]
pub(crate) struct ImpactTestHookGuard;

#[cfg(test)]
impl Drop for ImpactTestHookGuard {
    fn drop(&mut self) {
        IMPACT_TEST_HOOK.with(|hook| hook.borrow_mut().take());
    }
}

#[cfg(test)]
pub(crate) fn install_impact_test_hook(
    stage: ImpactTestStage,
    hook: impl FnOnce() + 'static,
) -> ImpactTestHookGuard {
    IMPACT_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some((stage, Box::new(hook))));
    ImpactTestHookGuard
}

#[cfg(test)]
fn run_impact_test_hook(stage: ImpactTestStage) {
    let hook = IMPACT_TEST_HOOK.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|(candidate, _)| *candidate == stage)
        {
            slot.take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
thread_local! {
    static BRIEF_TEST_HOOK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

#[cfg(test)]
pub(crate) struct BriefTestHookGuard;

#[cfg(test)]
impl Drop for BriefTestHookGuard {
    fn drop(&mut self) {
        BRIEF_TEST_HOOK.with(|hook| hook.borrow_mut().take());
    }
}

#[cfg(test)]
pub(crate) fn install_brief_test_hook(hook: impl FnOnce() + 'static) -> BriefTestHookGuard {
    BRIEF_TEST_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    BriefTestHookGuard
}

#[cfg(test)]
fn run_brief_test_hook() {
    let hook = BRIEF_TEST_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

impl ChangeImpactError {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRef => "invalid_ref",
            Self::RootMismatch => "root_mismatch",
            Self::IndexMissing => "index_missing",
            Self::IndexUnavailable => "index_unavailable",
            Self::SchemaIncompatible => "schema_incompatible",
            Self::IndexStale => "index_stale",
            Self::RebuildRequired => "index_rebuild_required",
            Self::IndexBusy => "index_busy",
            Self::SnapshotChanged => "snapshot_changed",
            Self::GitTimeout => "git_timeout",
            Self::GitOutputLimit => "git_output_limit",
        }
    }
}

impl std::fmt::Display for ChangeImpactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for ChangeImpactError {}

pub const BRIEF_MIN_BUDGET_TOKENS: u32 = 256;
pub const BRIEF_MAX_BUDGET_TOKENS: u32 = 8_000;
pub const BRIEF_DEFAULT_BUDGET_TOKENS: u32 = 2_000;
const BRIEF_CHANGED_FILE_LIMIT: usize = 100;
const BRIEF_CHANGED_SYMBOL_LIMIT: usize = 100;
const BRIEF_CALLER_LIMIT: usize = 100;
const BRIEF_CALLER_SEED_LIMIT: usize = 8;
const BRIEF_API_CROSSING_LIMIT: usize = 50;
const BRIEF_TEST_LIMIT: usize = 50;
const BRIEF_TEST_EVIDENCE_LIMIT: usize = 8;
const BRIEF_HISTORY_LIMIT: usize = 10;
const BRIEF_HISTORY_TERM_LIMIT: usize = 8;
const BRIEF_REPOSITORY_STRING_BYTES: usize = 512;
const BRIEF_DISCIPLINE_NOTE: &str =
    "Path classification routes follow-up evidence; it does not prove behavior.";

pub const CONCEPT_DEFAULT_TOP: u32 = 10;
pub const CONCEPT_MAX_TOP: u32 = 50;
pub const CONCEPT_QUERY_MAX_BYTES: usize = 256;
pub const CONCEPT_QUERY_TERM_LIMIT: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConceptError {
    InvalidArguments,
    IndexStale,
    SchemaIncompatible,
    SnapshotChanged,
    WorkLimitExceeded,
    /// Another process is writing the index. Retrying later succeeds.
    IndexBusy,
    Internal,
}

impl ConceptError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::IndexStale => "index_stale",
            Self::SchemaIncompatible => "schema_incompatible",
            Self::SnapshotChanged => "snapshot_changed",
            Self::WorkLimitExceeded => "work_limit_exceeded",
            Self::IndexBusy => "index_busy",
            Self::Internal => "internal_error",
        }
    }
}

impl std::fmt::Display for ConceptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for ConceptError {}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConceptResponse {
    pub schema_version: u32,
    pub repository_content_untrusted: bool,
    pub query_terms: Vec<String>,
    pub ranking_terms: Vec<String>,
    pub match_mode: ConceptMatchMode,
    pub minimum_matched_terms: u32,
    pub minimum_ranking_terms: u32,
    pub include_tests: bool,
    /// Exact qualifying FTS matches before output-safety validation and LIMIT.
    pub indexed_total: u32,
    pub count: u32,
    pub result_truncated: bool,
    pub unsafe_candidates_omitted: u32,
    pub truncated: bool,
    pub truncation_reason: Option<&'static str>,
    pub top: u32,
    pub freshness: ConceptFreshness,
    pub limits: ConceptLimits,
    pub precision_notes: Vec<String>,
    pub candidates: Vec<ConceptCandidate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConceptMatchMode {
    AllTerms,
    PartialTerms,
    AllAndPartialTerms,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConceptFreshness {
    pub status: String,
    pub extractor_contract: String,
    pub normalization_contract: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConceptLimits {
    pub query_bytes: u32,
    pub query_terms: u32,
    pub term_bytes: u32,
    pub top: u32,
    pub signature_shape_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConceptCandidate {
    pub name: String,
    pub kind: String,
    pub language: String,
    pub path: String,
    pub line: u32,
    pub signature_shape: String,
    pub matched_fields: Vec<String>,
    pub matched_terms: Vec<String>,
    pub citation: String,
    pub score: f64,
}

pub fn validate_concept_request(query: &str, top: u32) -> Result<Vec<String>, ConceptError> {
    if query.is_empty()
        || query.len() > CONCEPT_QUERY_MAX_BYTES
        || !(1..=CONCEPT_MAX_TOP).contains(&top)
    {
        return Err(ConceptError::InvalidArguments);
    }
    let terms = crate::store::concept_terms(query).ok_or(ConceptError::InvalidArguments)?;
    if terms.is_empty()
        || terms.len() > CONCEPT_QUERY_TERM_LIMIT
        || terms
            .iter()
            .any(|term| term.is_empty() || term.len() > crate::store::CONCEPT_TERM_MAX_BYTES)
    {
        return Err(ConceptError::InvalidArguments);
    }
    Ok(terms)
}

fn concept_match_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

#[cfg(test)]
pub(crate) fn concept_verified(
    store: &Store,
    query: &str,
    top: u32,
    expected_data_version: u64,
    freshness: ConceptFreshness,
) -> Result<ConceptResponse, ConceptError> {
    concept_verified_with_tests(store, query, top, false, expected_data_version, freshness)
}

#[cfg(test)]
thread_local! {
    pub(crate) static CONCEPT_TEST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn concept_verified_with_tests(
    store: &Store,
    query: &str,
    top: u32,
    include_tests: bool,
    expected_data_version: u64,
    freshness: ConceptFreshness,
) -> Result<ConceptResponse, ConceptError> {
    #[cfg(test)]
    CONCEPT_TEST_CALLS.with(|calls| calls.set(calls.get() + 1));
    let query_terms =
        crate::store::distinct_concept_query_terms(&validate_concept_request(query, top)?)
            .map_err(|_| ConceptError::Internal)?;
    let ranking_terms = crate::store::informative_concept_terms(query_terms.clone());
    let ranking_term_mask = query_terms
        .iter()
        .enumerate()
        .fold(0u32, |mask, (index, term)| {
            mask | if ranking_terms.contains(term) {
                1 << index
            } else {
                0
            }
        });
    let match_query = concept_match_query(&query_terms);
    store
        .begin_read_snapshot()
        .map_err(|_| ConceptError::SnapshotChanged)?;
    let search = store
        .search_concepts_bounded(&match_query, top, include_tests)
        .and_then(|(full_total, mut hits)| {
            if query_terms.len() >= 3 {
                let minimum = brief_u32(query_terms.len().div_ceil(2)).max(2);
                let minimum_ranking = minimum.min(3).min(brief_u32(ranking_terms.len()));
                let (total, partial_hits) = store.search_concepts_partial_bounded(
                    &query_terms,
                    ranking_term_mask,
                    minimum,
                    minimum_ranking,
                    top,
                    include_tests,
                )?;
                if total > full_total || full_total == 0 {
                    // Full matches have maximal primary and total term counts,
                    // so the shared ordering keeps them ahead of supplements.
                    let mode = if full_total == 0 {
                        ConceptMatchMode::PartialTerms
                    } else {
                        ConceptMatchMode::AllAndPartialTerms
                    };
                    return Ok((total, partial_hits, mode, minimum));
                }
            }
            let mask = (1u32 << query_terms.len()) - 1;
            for hit in &mut hits {
                hit.matched_term_mask = mask;
            }
            Ok((
                full_total,
                hits,
                ConceptMatchMode::AllTerms,
                brief_u32(query_terms.len()),
            ))
        });
    let documentation_stats = store.concept_documentation_stats();
    let end = store.end_read_snapshot();
    let data_version_after = store.data_version().map_err(|_| {
        if store.interrupt_source().is_some() {
            ConceptError::WorkLimitExceeded
        } else {
            ConceptError::SnapshotChanged
        }
    })?;
    end.map_err(|_| ConceptError::SnapshotChanged)?;
    if data_version_after != expected_data_version {
        return Err(ConceptError::SnapshotChanged);
    }
    let (indexed_total, hits, match_mode, minimum_matched_terms) = search.map_err(|_| {
        if store.interrupt_source().is_some() {
            ConceptError::WorkLimitExceeded
        } else {
            ConceptError::Internal
        }
    })?;
    let documentation_stats = documentation_stats.map_err(|_| {
        if store.interrupt_source().is_some() {
            ConceptError::WorkLimitExceeded
        } else {
            ConceptError::Internal
        }
    })?;

    let fetched_count = brief_u32(hits.len());
    let result_truncated = indexed_total > fetched_count;
    let mut unsafe_omitted = 0u32;
    let mut candidates = Vec::with_capacity(hits.len());
    for hit in hits {
        if !hit.score.is_finite() {
            unsafe_omitted = unsafe_omitted.saturating_add(1);
            continue;
        }
        let language = hit.language.unwrap_or_else(|| "unknown".to_string());
        let mut matched_fields = Vec::new();
        for (matched, field) in [
            (hit.name_matched, "name"),
            (hit.path_matched, "path"),
            (hit.signature_matched, "signature"),
            (hit.documentation_matched, "documentation"),
        ] {
            if matched {
                matched_fields.push(field.to_string());
            }
        }
        if matched_fields.is_empty() {
            unsafe_omitted = unsafe_omitted.saturating_add(1);
            continue;
        }
        candidates.push(ConceptCandidate {
            name: hit.name,
            kind: hit.kind,
            language,
            path: hit.path.clone(),
            line: hit.line,
            signature_shape: hit.signature_shape,
            matched_fields,
            matched_terms: query_terms
                .iter()
                .enumerate()
                .filter(|(index, _)| hit.matched_term_mask & (1u32 << index) != 0)
                .map(|(_, term)| term.clone())
                .collect(),
            citation: format!("{}:{}", hit.path, hit.line),
            score: hit.score,
        });
    }
    let mut precision_notes = vec![
        "bm25_score_is_query_local_lower_is_better_not_confidence".to_string(),
        "unicode_lowercase_without_canonical_equivalence".to_string(),
        "porter_stemming_not_semantic_equivalence".to_string(),
        "query_terms_deduplicated_by_fts_token_sequence_first_spelling_retained".to_string(),
        "partial_rank_counts_ranking_terms_then_all_terms_then_bm25".to_string(),
        "full_matches_precede_partial_supplements_in_the_same_bounded_page".to_string(),
        "partial_requires_up_to_three_non_grammar_terms_within_original_floor".to_string(),
        "rust_test_attributes_and_canonical_cfg_test_module_descendants_excluded_unless_include_tests".to_string(),
        "compound_cfg_unmarked_tests_and_non_rust_test_scopes_are_not_classified".to_string(),
        "english_function_words_zero_primary_partial_ranking_weight_unless_all_are_function_words"
            .to_string(),
        format!(
            "documentation_search_supported_languages:{}",
            crate::store::CONCEPT_DOCUMENTATION_SUPPORTED_LANGUAGES
        ),
        "documentation_search_bounded_normalized_tokens_only".to_string(),
        format!(
            "documentation_secret_omitted:{}",
            documentation_stats.secret_omitted
        ),
        format!(
            "documentation_size_omitted:{}",
            documentation_stats.size_omitted
        ),
        format!(
            "documentation_unsupported_language_files:{}",
            documentation_stats.unsupported_language_files
        ),
    ];
    if unsafe_omitted > 0 {
        precision_notes.push(format!("unsafe_candidates_omitted:{unsafe_omitted}"));
    }
    let truncation_reason = match (result_truncated, unsafe_omitted > 0) {
        (true, true) => Some("top_and_unsafe_candidates"),
        (true, false) => Some("top"),
        (false, true) => Some("unsafe_candidates"),
        (false, false) => None,
    };
    Ok(ConceptResponse {
        schema_version: 5,
        repository_content_untrusted: true,
        minimum_ranking_terms: if match_mode != ConceptMatchMode::AllTerms {
            minimum_matched_terms
                .min(3)
                .min(brief_u32(ranking_terms.len()))
        } else {
            brief_u32(ranking_terms.len())
        },
        include_tests,
        query_terms,
        ranking_terms,
        match_mode,
        minimum_matched_terms,
        indexed_total,
        count: brief_u32(candidates.len()),
        result_truncated,
        unsafe_candidates_omitted: unsafe_omitted,
        truncated: truncation_reason.is_some(),
        truncation_reason,
        top,
        freshness,
        limits: ConceptLimits {
            query_bytes: CONCEPT_QUERY_MAX_BYTES as u32,
            query_terms: CONCEPT_QUERY_TERM_LIMIT as u32,
            term_bytes: crate::store::CONCEPT_TERM_MAX_BYTES as u32,
            top: CONCEPT_MAX_TOP,
            signature_shape_bytes: crate::store::CONCEPT_SIGNATURE_MAX_BYTES as u32,
        },
        precision_notes,
        candidates,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BriefRole {
    Planner,
    Executor,
    Auditor,
}

impl BriefRole {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "planner" => Some(Self::Planner),
            "executor" => Some(Self::Executor),
            "auditor" => Some(Self::Auditor),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planner => "planner",
            Self::Executor => "executor",
            Self::Auditor => "auditor",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BriefError {
    InvalidArguments,
    InvalidRef,
    RootMismatch,
    IndexStale,
    SchemaIncompatible,
    SnapshotChanged,
    WorkLimitExceeded,
    /// Another process is writing the index. Retrying later succeeds.
    IndexBusy,
    Serialization,
    BudgetTooSmall {
        minimum_tokens: u32,
    },
}

impl BriefError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::InvalidRef => "invalid_ref",
            Self::RootMismatch => "root_mismatch",
            Self::IndexStale => "index_stale",
            Self::SchemaIncompatible => "schema_incompatible",
            Self::SnapshotChanged => "snapshot_changed",
            Self::WorkLimitExceeded => "work_limit_exceeded",
            Self::IndexBusy => "index_busy",
            Self::Serialization => "serialization_failed",
            Self::BudgetTooSmall { .. } => "budget_too_small",
        }
    }
}

impl std::fmt::Display for BriefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for BriefError {}

impl From<ChangeImpactError> for BriefError {
    fn from(error: ChangeImpactError) -> Self {
        match error {
            ChangeImpactError::InvalidRef => Self::InvalidRef,
            ChangeImpactError::RootMismatch => Self::RootMismatch,
            ChangeImpactError::SchemaIncompatible => Self::SchemaIncompatible,
            // The brief opens or builds its own index first, so these only
            // mean that its index lost its repository binding.
            ChangeImpactError::IndexMissing
            | ChangeImpactError::IndexUnavailable
            | ChangeImpactError::IndexStale => Self::IndexStale,
            ChangeImpactError::RebuildRequired => Self::WorkLimitExceeded,
            ChangeImpactError::IndexBusy => Self::IndexBusy,
            ChangeImpactError::SnapshotChanged => Self::SnapshotChanged,
            ChangeImpactError::GitTimeout | ChangeImpactError::GitOutputLimit => {
                Self::WorkLimitExceeded
            }
        }
    }
}

pub type BriefEnvelopeSizer<'a> = dyn Fn(&BriefPacket) -> Result<usize, BriefError> + 'a;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefPacket {
    pub schema_version: u32,
    pub repository_content_untrusted: bool,
    pub role: BriefRole,
    pub freshness: BriefFreshness,
    pub baseline: BriefBaseline,
    pub scope: BriefScope,
    pub budget: BriefBudget,
    pub changes: BriefChanges,
    pub disciplines: BriefDisciplines,
    pub callers: BriefCollection<BriefCaller>,
    pub api_crossings: BriefCollection<BriefApiCrossing>,
    pub tests: BriefCollection<BriefTest>,
    pub history: BriefHistory,
    pub citations: BriefCollection<BriefHistoryCitation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engrams: Option<BriefCollection<BriefEngram>>,
    pub omitted: BriefOmitted,
    pub limits: BriefLimits,
    pub precision_notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefFreshness {
    pub structural: BriefFreshnessState,
    pub history: BriefFreshnessState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefFreshnessState {
    pub status: String,
    pub checked_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefBaseline {
    pub requested_ref: String,
    pub baseline_oid: String,
    pub head_oid: String,
    pub includes_worktree: bool,
    pub includes_untracked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefScope {
    pub repository_relative_root: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefBudget {
    pub requested_tokens: u32,
    pub estimated_tokens: u32,
    pub final_envelope_bytes: u32,
    pub minimum_tokens: u32,
    pub bytes_per_token: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefCollection<T> {
    /// Exact candidate count, or null when an upstream work cap only proves a
    /// lower bound.
    pub total: Option<u32>,
    pub returned: u32,
    pub items: Vec<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefChanges {
    pub files: BriefCollection<BriefChangedFile>,
    pub symbols: BriefCollection<BriefChangedSymbol>,
}

/// Compact evidence-routing signals from the change-impact path classifier.
/// These are counts and rules only: raw sample paths remain in `changes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefDisciplines {
    /// Number of changed paths the classifier observed before brief budget
    /// admission removed any `changes.files` candidates.
    pub change_impact_file_count: u32,
    pub detected: Vec<BriefDisciplineSignal>,
    /// A classifier signal was withheld because its static label could not be
    /// safely represented. This should normally remain zero.
    pub detected_unsafe_omitted: u32,
    /// Number of returned changed paths that did not match a known discipline.
    pub unclassified_count: u32,
    /// Present when change-impact could only classify a returned file subset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_incomplete_reason: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefDisciplineSignal {
    pub name: String,
    pub basis: String,
    pub file_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefChangedFile {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefChangedSymbol {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub change: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefCaller {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub minimum_depth: u32,
    /// Exact count before this row's bounded seed projection.
    pub seed_total: u32,
    /// True when `seeds` is a bounded prefix rather than every changed symbol
    /// that led to this caller candidate.
    pub seeds_truncated: bool,
    /// Changed symbols that led to this caller candidate. Repository strings
    /// are bounded and sanitized for the brief envelope.
    pub seeds: Vec<BriefSeed>,
    /// Same-name definitions can make this caller an over-approximate impact
    /// candidate until the relationship is resolved in source.
    pub name_collision_count: u32,
    /// Source-language extraction and resolution limits from change impact.
    pub edge_precision: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefApiCrossing {
    pub seed: BriefSeed,
    pub changed_component: String,
    pub impacted: BriefSymbol,
    pub impacted_component: String,
    pub minimum_depth: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefSymbol {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefSeed {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_resolution_count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefTest {
    pub file: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
    pub classification: String,
    pub minimum_depth: Option<u32>,
    pub confidence: String,
    /// Exact count before this row's bounded evidence projection.
    pub evidence_total: u32,
    /// True when `evidence` is a bounded prefix rather than every static reason
    /// that selected this candidate.
    pub evidence_truncated: bool,
    pub evidence: Vec<BriefTestEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefTestEvidence {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<BriefSeed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefHistory {
    pub query_terms: Vec<String>,
    pub query_performed: bool,
    pub empty_reason: Option<String>,
    pub total: Option<u32>,
    pub returned: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefHistoryCitation {
    pub path: String,
    pub kind: String,
    pub matched_terms: Vec<String>,
    pub rank: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefEngram {
    pub id: String,
    pub path: &'static str,
    pub line: u32,
    pub status: &'static str,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BriefOmissionCount {
    /// Exact count when `source_limit_exact` is true, otherwise a lower bound.
    pub source_limit: u32,
    pub source_limit_exact: bool,
    pub unsafe_content: u32,
    pub budget: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BriefOmitted {
    pub changed_files: BriefOmissionCount,
    pub changed_symbols: BriefOmissionCount,
    pub callers: BriefOmissionCount,
    pub api_crossings: BriefOmissionCount,
    pub tests: BriefOmissionCount,
    pub history_citations: BriefOmissionCount,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engrams: Option<BriefOmissionCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BriefLimits {
    pub changed_files: u32,
    pub changed_symbols: u32,
    pub callers: u32,
    pub caller_seeds: u32,
    pub api_crossings: u32,
    pub tests: u32,
    pub test_evidence: u32,
    pub history_citations: u32,
    pub history_terms: u32,
    pub impact_depth: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckedSnapshotToken {
    data_version: u64,
    structural_worktree_token: String,
    history_inventory_token: String,
    history_freshness: crate::indexer::ProjectHistoryFreshness,
    rust_crates: Option<rust_crates::Bindings>,
    cli_files: Vec<String>,
}

struct StoreReadSnapshot<'a> {
    store: &'a Store,
    active: bool,
}

impl<'a> StoreReadSnapshot<'a> {
    fn begin(store: &'a Store) -> rusqlite::Result<Self> {
        store.begin_read_snapshot()?;
        Ok(Self {
            store,
            active: true,
        })
    }

    fn finish(mut self) -> rusqlite::Result<()> {
        self.store.end_read_snapshot()?;
        self.active = false;
        Ok(())
    }
}

impl Drop for StoreReadSnapshot<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.store.end_read_snapshot();
        }
    }
}

fn history_snapshot_error(error: crate::indexer::IndexError) -> ChangeImpactError {
    match error {
        crate::indexer::IndexError::Cancelled | crate::indexer::IndexError::DeadlineExceeded => {
            ChangeImpactError::GitTimeout
        }
        crate::indexer::IndexError::SnapshotChanged => ChangeImpactError::SnapshotChanged,
        _ => ChangeImpactError::IndexStale,
    }
}

pub(crate) fn checked_snapshot_token(
    store: &Store,
    repository_root: &Path,
    structural_worktree_token: &str,
) -> Result<CheckedSnapshotToken, ChangeImpactError> {
    let data_version = store
        .data_version()
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    let (history_inventory_token, history_freshness) =
        crate::indexer::Indexer::new(repository_root)
            .live_project_history_inventory(store)
            .map_err(history_snapshot_error)?;
    if history_freshness == crate::indexer::ProjectHistoryFreshness::SnapshotChanged {
        return Err(ChangeImpactError::SnapshotChanged);
    }
    Ok(CheckedSnapshotToken {
        data_version,
        structural_worktree_token: structural_worktree_token.to_string(),
        history_inventory_token,
        history_freshness,
        rust_crates: None,
        cli_files: Vec::new(),
    })
}

fn validate_checked_snapshot(
    store: &Store,
    repository_root: &Path,
    expected: &CheckedSnapshotToken,
    structural_worktree_token: &str,
) -> Result<(), ChangeImpactError> {
    if structural_worktree_token != expected.structural_worktree_token
        || store
            .data_version()
            .map_err(|_| ChangeImpactError::SnapshotChanged)?
            != expected.data_version
    {
        return Err(ChangeImpactError::SnapshotChanged);
    }
    let (history_inventory_token, freshness) = crate::indexer::Indexer::new(repository_root)
        .live_project_history_inventory(store)
        .map_err(history_snapshot_error)?;
    if freshness == crate::indexer::ProjectHistoryFreshness::SnapshotChanged
        || history_inventory_token != expected.history_inventory_token
        || freshness != expected.history_freshness
    {
        return Err(ChangeImpactError::SnapshotChanged);
    }
    if !expected.cli_files.is_empty() {
        let root = crate::bounded_fs::RootCapability::open(repository_root)
            .map_err(|_| ChangeImpactError::SnapshotChanged)?;
        let control = crate::bounded_fs::ReadControl {
            deadline: store.request_deadline(),
            interrupted: Some(&|| store.work_interrupted()),
        };
        for file in &expected.cli_files {
            if !indexed_path_current(store, &root, file, control)? {
                return Err(ChangeImpactError::SnapshotChanged);
            }
        }
    }
    if let Some(bindings) = &expected.rust_crates {
        if rust_crates::bindings(store, repository_root)?.as_ref() != Some(bindings) {
            return Err(ChangeImpactError::SnapshotChanged);
        }
    }
    Ok(())
}

/// Revalidate every mutable source behind a previously built impact response.
/// The changed-file projection may be intentionally partial, so its original
/// cap and non-UTF-8 omission state are part of the comparison.
pub(crate) fn validate_change_impact_snapshot(
    store: &Store,
    requested_root: &Path,
    impact: &ChangeImpactResponse,
    deadline: Option<std::time::Instant>,
) -> Result<(), ChangeImpactError> {
    validate_change_impact_snapshot_ignoring_path(store, requested_root, impact, None, deadline)
}

pub(crate) fn validate_change_impact_snapshot_ignoring_path(
    store: &Store,
    requested_root: &Path,
    impact: &ChangeImpactResponse,
    ignored_path: Option<&Path>,
    deadline: Option<std::time::Instant>,
) -> Result<(), ChangeImpactError> {
    let repository_root =
        owning_repository(requested_root).ok_or(ChangeImpactError::RootMismatch)?;
    let root_capability = crate::bounded_fs::RootCapability::open(&repository_root)
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    let checked = impact
        .checked_snapshot
        .as_ref()
        .ok_or(ChangeImpactError::SnapshotChanged)?;
    let expected_files = impact
        .changes
        .files
        .items
        .iter()
        .map(|file| crate::git::WorkingTreeChangedFile {
            path: file.path.clone(),
            status: file.status.clone(),
        })
        .collect::<Vec<_>>();
    let ignored_path_prefix = ignored_path
        .and_then(|path| path.strip_prefix(&repository_root).ok())
        .map(|relative| {
            crate::bounded_fs::normalize_repository_relative_path(relative)
                .map_err(|_| ChangeImpactError::SnapshotChanged)
        })
        .transpose()?;
    let interrupted = || store.work_interrupted();
    crate::git::validate_working_tree_projection_controlled(
        &repository_root,
        &impact.baseline.baseline_oid,
        &impact.baseline.head_oid,
        crate::git::WorkingTreeSnapshotExpectation {
            files: &expected_files,
            files_truncated: impact.worktree_files_truncated,
            skipped_non_utf8_paths: impact.skipped_non_utf8_paths,
            token: &impact.snapshot_token,
            ignored_path_prefix: ignored_path_prefix.as_deref(),
        },
        deadline,
        Some(&interrupted),
    )?;
    validate_checked_snapshot(store, &repository_root, checked, &impact.snapshot_token)?;
    root_capability
        .verify()
        .map_err(|_| ChangeImpactError::SnapshotChanged)
}

/// `impact` answers from the whole graph, so any indexable file that differs
/// from the index can make the answer old, not only the files in the `--since`
/// diff. With the commit the last complete index recorded, the paths compared
/// are the `--since` diff, every path that differs from that commit now, and
/// the paths whose rows could differ from it. Without that commit the full
/// source scan decides. A path with no extractor is never in the index, so a
/// change to it cannot make the graph old and it is not compared.
fn ensure_index_matches_worktree(
    store: &Store,
    repository_root: &Path,
    root_capability: &crate::bounded_fs::RootCapability,
    since_paths: impl IntoIterator<Item = String>,
) -> Result<(), ChangeImpactError> {
    let interrupted = || store.work_interrupted();
    let control = crate::bounded_fs::ReadControl {
        deadline: store.request_deadline(),
        interrupted: Some(&interrupted),
    };
    let mut paths: BTreeSet<String> = since_paths.into_iter().collect();
    match changed_since_indexed_commit(store, repository_root, control)? {
        Some(changed) => paths.extend(changed),
        None => ensure_full_scan_current(store, repository_root, control)?,
    }
    for path in &paths {
        if crate::indexer::extractor_for_path(Path::new(path)).is_none() {
            continue;
        }
        if !indexed_path_current(store, root_capability, path, control)? {
            return Err(ChangeImpactError::IndexStale);
        }
    }
    Ok(())
}

/// Paths that can differ from the index, or `None` when the index recorded
/// no commit, the commit is gone, or the list is incomplete.
fn changed_since_indexed_commit(
    store: &Store,
    repository_root: &Path,
    control: crate::bounded_fs::ReadControl<'_>,
) -> Result<Option<BTreeSet<String>>, ChangeImpactError> {
    let Some(bound) = store
        .indexed_commit()
        .map_err(|_| ChangeImpactError::IndexUnavailable)?
    else {
        return Ok(None);
    };
    let files = match crate::git::complete_worktree_paths_controlled(
        repository_root,
        &bound.commit,
        None,
        control.deadline,
        control.interrupted,
    ) {
        Ok(Some(files)) => files,
        Ok(None)
        | Err(
            crate::git::WorkingTreeDiffError::InvalidRef
            | crate::git::WorkingTreeDiffError::GitUnavailable,
        ) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut paths = bound.changed_paths;
    paths.extend(files.into_iter().map(|file| file.path));
    Ok(Some(paths))
}

fn ensure_full_scan_current(
    store: &Store,
    repository_root: &Path,
    control: crate::bounded_fs::ReadControl<'_>,
) -> Result<(), ChangeImpactError> {
    let (source_cap, source_bytes_cap) = crate::indexer::IndexLimits::MANUAL.source_caps();
    match crate::indexer::stale_paths_controlled(
        store,
        repository_root,
        1,
        source_cap,
        source_bytes_cap,
        control,
    ) {
        Ok(scan) if scan.paths.is_empty() => Ok(()),
        Ok(_) => Err(ChangeImpactError::IndexStale),
        Err(
            crate::indexer::IndexError::Cancelled | crate::indexer::IndexError::DeadlineExceeded,
        ) => Err(ChangeImpactError::GitTimeout),
        Err(crate::indexer::IndexError::SnapshotChanged) => Err(ChangeImpactError::SnapshotChanged),
        Err(_) => Err(ChangeImpactError::IndexStale),
    }
}

/// Whether the index holds what a full index of this path would hold now:
/// the same bytes for an indexed path, and no row for a path the indexer
/// skips, such as a deleted, binary, too large or non-regular file.
fn indexed_path_current(
    store: &Store,
    root_capability: &crate::bounded_fs::RootCapability,
    path: &str,
    control: crate::bounded_fs::ReadControl<'_>,
) -> Result<bool, ChangeImpactError> {
    let stored = store
        .file_content_sha256(path)
        .map_err(|_| ChangeImpactError::IndexUnavailable)?;
    let indexed = stored.is_some();
    if !indexed && crate::indexer::has_skipped_component(Path::new(path)) {
        return Ok(true);
    }
    let read = crate::bounded_fs::read_regular_file_with_capability(
        root_capability,
        Path::new(path),
        crate::indexer::MAX_INDEXABLE_FILE_SIZE,
        crate::indexer::MAX_INDEXABLE_FILE_SIZE,
        control,
    );
    match read {
        Ok(file) => Ok(match stored.as_deref().filter(|value| !value.is_empty()) {
            Some(digest) => crate::hex::sha256(file.bytes) == digest,
            None => !indexed && crate::indexer::is_binary_content(&file.bytes),
        }),
        Err(crate::bounded_fs::BoundedReadError::TooLarge { .. }) => Ok(!indexed),
        Err(crate::bounded_fs::BoundedReadError::NotRegular) => Ok(!indexed),
        Err(crate::bounded_fs::BoundedReadError::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(!indexed)
        }
        Err(
            crate::bounded_fs::BoundedReadError::Interrupted
            | crate::bounded_fs::BoundedReadError::DeadlineExceeded,
        ) => Err(ChangeImpactError::GitTimeout),
        Err(_) => Err(ChangeImpactError::SnapshotChanged),
    }
}

impl From<crate::git::WorkingTreeDiffError> for ChangeImpactError {
    fn from(error: crate::git::WorkingTreeDiffError) -> Self {
        match error {
            crate::git::WorkingTreeDiffError::InvalidRef
            | crate::git::WorkingTreeDiffError::GitUnavailable => Self::InvalidRef,
            crate::git::WorkingTreeDiffError::SnapshotChanged => Self::SnapshotChanged,
            crate::git::WorkingTreeDiffError::GitTimeout => Self::GitTimeout,
            crate::git::WorkingTreeDiffError::GitOutputLimit => Self::GitOutputLimit,
            crate::git::WorkingTreeDiffError::IndexStale => Self::IndexStale,
        }
    }
}

fn owning_repository(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    canonical
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

fn visible_precision(path: &str) -> Vec<String> {
    let precision = lang_precision(path);
    let mut values = vec![
        format!("{}:{}", precision.confidence, precision.resolution),
        format!("targets:{}", precision.target_resolution),
    ];
    values.extend(
        precision
            .limitations
            .into_iter()
            .map(|value| value.to_string()),
    );
    values.sort();
    values.dedup();
    values
}

const DISCIPLINE_SAMPLE: usize = 20;

const DISCIPLINE_NOTE: &str = "Path-based classification proposes an evidence set; \
it does not replace reading the change. Only what a path can establish is classified — \
component file types, test-file naming, and a SQL file or migrations directory. \
Anything else is listed unclassified rather than guessed, so a queue consumer in a \
plain `.ts` file will not be labelled. A detected `migration` is a strict-mode trigger, \
not a verdict about what the migration does.";

fn migration_like_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".sql") {
        return true;
    }
    lower
        .split('/')
        .any(|part| matches!(part, "migrations" | "migration" | "migrate"))
}

fn frontend_like_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let ext = match lower.rsplit_once('.') {
        Some((_, ext)) => ext,
        None => return false,
    };
    matches!(
        ext,
        "tsx" | "jsx" | "vue" | "css" | "scss" | "sass" | "less"
    )
}

struct DisciplineRule {
    name: &'static str,
    basis: &'static str,
    matches: fn(&str) -> bool,
}

fn classify_disciplines(files: &[ChangedFile]) -> ImpactDisciplines {
    let rules = [
        DisciplineRule {
            name: "frontend",
            basis: "component or stylesheet file type",
            matches: frontend_like_path,
        },
        DisciplineRule {
            name: "qa",
            basis: "test-file naming convention",
            matches: test_like_path,
        },
        DisciplineRule {
            name: "migration",
            basis: "SQL file type or a migrations directory",
            matches: migration_like_path,
        },
    ];

    let mut detected = Vec::new();
    let mut classified = std::collections::HashSet::<&str>::new();
    for rule in rules {
        let hits: Vec<&str> = files
            .iter()
            .map(|file| file.path.as_str())
            .filter(|path| (rule.matches)(path))
            .collect();
        if hits.is_empty() {
            continue;
        }
        classified.extend(hits.iter().copied());
        detected.push(DisciplineSignal {
            name: rule.name.to_string(),
            basis: rule.basis.to_string(),
            file_count: hits.len() as u32,
            files: hits
                .iter()
                .take(DISCIPLINE_SAMPLE)
                .map(|path| path.to_string())
                .collect(),
        });
    }

    let unclassified_paths = files
        .iter()
        .map(|file| file.path.as_str())
        .filter(|path| !classified.contains(path))
        .map(|path| path.to_string())
        .collect::<Vec<_>>();
    let unclassified_total = unclassified_paths.len();
    let unclassified = unclassified_paths
        .into_iter()
        .take(DISCIPLINE_SAMPLE)
        .collect::<Vec<_>>();
    let unclassified_omitted = (unclassified_total > unclassified.len())
        .then(|| u32::try_from(unclassified_total - unclassified.len()).unwrap_or(u32::MAX));

    ImpactDisciplines {
        detected,
        unclassified,
        unclassified_omitted,
        note: DISCIPLINE_NOTE.to_string(),
        scope_incomplete_reason: None,
    }
}

fn test_like_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    lower
        .split('/')
        .any(|part| part == "test" || part == "tests" || part == "spec")
        || basename.starts_with("test_")
        || basename.ends_with("_test.rs")
        || basename.contains(".test.")
        || basename.contains(".spec.")
        || basename.ends_with("tests.rs")
}

fn test_symbol(symbol: &Symbol) -> bool {
    let lower_name = symbol.name.to_ascii_lowercase();
    let decorators = symbol.decorators.as_deref().unwrap_or("");
    let lifecycle = [
        "setup",
        "teardown",
        "setup_method",
        "teardown_method",
        "beforeeach",
        "aftereach",
        "beforeall",
        "afterall",
        "testinitialize",
        "testcleanup",
    ];
    if lifecycle.contains(&lower_name.as_str())
        || decorators.contains(",fixture,")
        || decorators.contains(",pytest.fixture,")
        || decorators.contains(",SetUp,")
        || decorators.contains(",TearDown,")
    {
        return false;
    }
    (test_like_path(&symbol.file_path)
        && (lower_name.starts_with("test") || matches!(lower_name.as_str(), "it" | "spec")))
        || test_attribute(decorators)
}

fn test_attribute(decorators: &str) -> bool {
    [
        ",test,",
        ",tokio::test,",
        ",async_std::test,",
        ",Fact,",
        ",Theory,",
        ",TestMethod,",
        ",TestCase,",
        ",ParameterizedTest,",
    ]
    .iter()
    .any(|marker| decorators.contains(marker))
}

fn symbol_evidence(symbol: &Symbol) -> SymbolEvidence {
    SymbolEvidence {
        file: symbol.file_path.clone(),
        name: symbol.name.clone(),
        kind: symbol.kind.clone(),
        line: symbol.line_start,
    }
}

fn bounded_collection<T>(mut items: Vec<T>, limit: usize, reason: &str) -> Collection<T> {
    let total = items.len();
    let truncated = total > limit;
    if truncated {
        items.truncate(limit);
    }
    Collection {
        total: Some(total as u32),
        returned: items.len() as u32,
        truncated,
        truncation_reason: truncated.then(|| reason.to_string()),
        items,
    }
}

fn work_limited_collection<T>(items: Vec<T>) -> Collection<T> {
    Collection {
        total: None,
        returned: items.len() as u32,
        truncated: true,
        truncation_reason: Some("work_limit".to_string()),
        items,
    }
}

fn incomplete_input_collection<T>(
    mut items: Vec<T>,
    limit: usize,
    input_reason: &str,
    output_reason: &str,
) -> Collection<T> {
    let output_truncated = items.len() > limit;
    if output_truncated {
        items.truncate(limit);
    }
    Collection {
        total: None,
        returned: u32::try_from(items.len()).unwrap_or(u32::MAX),
        truncated: true,
        truncation_reason: Some(if output_truncated {
            format!("{input_reason}_and_{output_reason}")
        } else {
            input_reason.to_string()
        }),
        items,
    }
}

fn consume_graph_precision_interrupt(
    store: &Store,
    had_parent_budget: bool,
    interrupt_before: Option<InterruptSource>,
) -> bool {
    match store.interrupt_source() {
        None => true,
        Some(InterruptSource::Budget) if !had_parent_budget && interrupt_before.is_none() => {
            store.consume_budget_interrupt()
        }
        Some(InterruptSource::Budget | InterruptSource::Cancel) => false,
    }
}

const TEST_PAGE_SIZE: usize = 500;
const HEURISTIC_PATH_LIMIT: usize = 50_000;

#[derive(Default)]
pub(crate) struct TestCursor<'a> {
    offset: usize,
    raw: &'a str,
}

impl<'a> TestCursor<'a> {
    pub(crate) fn parse(raw: &'a str) -> Option<Self> {
        if raw.len() > 73 {
            return None;
        }
        let (position, digest) = raw.strip_prefix("v1.")?.split_once('.')?;
        let offset = position.parse::<usize>().ok()?;
        (offset > 0
            && offset
                <= crate::store::HEURISTIC_SYMBOL_LIMIT
                    + IMPACT_ROW_LIMIT
                    + CHANGE_SEED_LIMIT
                    + rust_cli::LINK_LIMIT
            && offset.is_multiple_of(TEST_PAGE_SIZE)
            && offset.to_string() == position
            && crate::hex::is_lower(digest, 64))
        .then_some(Self { offset, raw })
    }

    fn next(
        &self,
        store: &Store,
        complete: bool,
        binding: impl Serialize,
        graph: &[TestCandidate],
        heuristics: &[SymbolEvidence],
    ) -> Result<Option<String>, ChangeImpactError> {
        use sha2::{Digest, Sha256};
        let total = graph.len() + heuristics.len();
        if self.offset > 0 && (!complete || self.offset >= total) {
            return Err(ChangeImpactError::SnapshotChanged);
        }
        if !complete || total <= TEST_PAGE_SIZE {
            return Ok(None);
        }
        let mut digest = Sha256::new();
        let mut writer = crate::hex::Sha256Writer {
            hasher: &mut digest,
            inner: std::io::sink(),
        };
        serde_json::to_writer(&mut writer, &(binding, graph))
            .map_err(|_| ChangeImpactError::SnapshotChanged)?;
        for chunk in heuristics.chunks(256) {
            if store.work_interrupted() {
                return Err(ChangeImpactError::GitTimeout);
            }
            serde_json::to_writer(&mut writer, chunk)
                .map_err(|_| ChangeImpactError::SnapshotChanged)?;
        }
        let cursor = |offset: usize| {
            let hash = digest
                .clone()
                .chain_update((offset as u64).to_le_bytes())
                .finalize();
            format!("v1.{offset}.{}", crate::hex::encode(&hash))
        };
        if self.offset > 0 && self.raw != cursor(self.offset) {
            return Err(ChangeImpactError::SnapshotChanged);
        }
        let next = self.offset + TEST_PAGE_SIZE;
        Ok((next < total).then(|| cursor(next)))
    }
}

fn component_test_keys(
    store: &Store,
    components: &[String],
) -> Result<Option<Vec<SymbolEvidence>>, ChangeImpactError> {
    const TEST_KEY_BYTES: usize = 16 * 1024 * 1024;
    if store
        .scoped_paths_in_components(components, HEURISTIC_PATH_LIMIT + 1)
        .map_err(|_| ChangeImpactError::SnapshotChanged)?
        .len()
        > HEURISTIC_PATH_LIMIT
    {
        return Ok(None);
    }
    let mut keys = Vec::new();
    let mut bytes = 0;
    let complete = store
        .scan_component_tests(components, |symbol| {
            if test_symbol(&symbol) {
                let key = symbol_evidence(&symbol);
                if keys.last() != Some(&key) {
                    bytes += key.file.len() + key.name.len() + key.kind.len();
                    if bytes > TEST_KEY_BYTES {
                        return false;
                    }
                    keys.push(key);
                }
            }
            true
        })
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    Ok(complete.then_some(keys))
}

fn add_graph_test(
    tests: &mut BTreeMap<SymbolEvidence, TestCandidate>,
    symbol: &SymbolEvidence,
    depth: u32,
    evidence: impl IntoIterator<Item = TestEvidence>,
) {
    let candidate = tests
        .entry(symbol.clone())
        .or_insert_with(|| TestCandidate {
            symbol: symbol.clone(),
            classification: "transitive".to_string(),
            minimum_depth: Some(depth),
            confidence: lang_precision(&symbol.file).confidence.to_string(),
            evidence: Vec::new(),
        });
    let nearest = depth.min(candidate.minimum_depth.unwrap_or(depth));
    candidate.minimum_depth = Some(nearest);
    if nearest <= 1 {
        candidate.classification = "direct".to_string();
    }
    candidate.evidence.extend(evidence);
}

fn component_test_evidence(file: &str) -> TestEvidence {
    TestEvidence {
        dispatch: None,
        kind: if test_like_path(file) {
            "same_component_test_filename"
        } else {
            "same_component_test_attribute"
        }
        .to_string(),
        seed: None,
        component: Some(component_for_file("", "directory", file, 1)),
    }
}

pub fn change_impact(
    store: &Store,
    requested_root: &Path,
    git_ref: &str,
    max_depth: u32,
    top: usize,
) -> Result<ChangeImpactResponse, ChangeImpactError> {
    change_impact_page(store, requested_root, git_ref, max_depth, top, None)
        .map(|(response, _)| response)
}

pub(crate) fn change_impact_page(
    store: &Store,
    requested_root: &Path,
    git_ref: &str,
    max_depth: u32,
    top: usize,
    cursor: Option<TestCursor<'_>>,
) -> Result<(ChangeImpactResponse, Option<String>), ChangeImpactError> {
    change_impact_ranked(
        store,
        requested_root,
        git_ref,
        max_depth,
        top,
        RankedTests::Page(cursor),
    )
}

pub(crate) enum RankedTests<'a> {
    Page(Option<TestCursor<'a>>),
    Visit(&'a mut dyn FnMut(TestCandidate)),
}

pub(crate) fn change_impact_ranked(
    store: &Store,
    requested_root: &Path,
    git_ref: &str,
    max_depth: u32,
    top: usize,
    output: RankedTests<'_>,
) -> Result<(ChangeImpactResponse, Option<String>), ChangeImpactError> {
    if !(1..=5).contains(&max_depth) || !(1..=500).contains(&top) {
        return Err(ChangeImpactError::InvalidRef);
    }
    let requested_root = requested_root
        .canonicalize()
        .map_err(|_| ChangeImpactError::RootMismatch)?;
    let repository_root =
        owning_repository(&requested_root).ok_or(ChangeImpactError::RootMismatch)?;
    let data_version_before = store
        .data_version()
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    let read_snapshot =
        StoreReadSnapshot::begin(store).map_err(|_| ChangeImpactError::SnapshotChanged)?;
    let stored_root = store
        .meta_value("index_root")
        .map_err(|_| ChangeImpactError::IndexUnavailable)?
        .ok_or(ChangeImpactError::IndexMissing)?;
    let stored_root = PathBuf::from(stored_root)
        .canonicalize()
        .map_err(|_| ChangeImpactError::RootMismatch)?;
    if stored_root != repository_root {
        return Err(ChangeImpactError::RootMismatch);
    }
    let root_capability = crate::bounded_fs::RootCapability::open(&repository_root)
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    let scope = requested_root
        .strip_prefix(&repository_root)
        .ok()
        .filter(|value| !value.as_os_str().is_empty())
        .map(|value| {
            crate::bounded_fs::normalize_repository_relative_path(value)
                .map_err(|_| ChangeImpactError::RootMismatch)
        })
        .transpose()?
        .unwrap_or_else(|| ".".to_string());

    let interrupted = || store.work_interrupted();
    let working = crate::diff::symbols_changed_in_worktree_controlled(
        store,
        &repository_root,
        git_ref,
        store.request_deadline(),
        Some(&interrupted),
    )?;
    ensure_index_matches_worktree(
        store,
        &repository_root,
        &root_capability,
        working.files.iter().map(|file| file.path.clone()),
    )?;

    let mut changed_symbols = Vec::new();
    changed_symbols.extend(working.diff.added.iter().map(|symbol| ChangedSymbol {
        file: symbol.file.clone(),
        name: symbol.name.clone(),
        kind: symbol.kind.clone(),
        line: symbol.line,
        change: "added".to_string(),
    }));
    changed_symbols.extend(working.diff.removed.iter().map(|symbol| ChangedSymbol {
        file: symbol.file.clone(),
        name: symbol.name.clone(),
        kind: symbol.kind.clone(),
        line: symbol.line,
        change: "removed".to_string(),
    }));
    changed_symbols.extend(
        working
            .diff
            .signature_changed
            .iter()
            .map(|symbol| ChangedSymbol {
                file: symbol.file.clone(),
                name: symbol.name.clone(),
                kind: symbol.kind.clone(),
                line: symbol.new_line,
                change: "signature_changed".to_string(),
            }),
    );
    changed_symbols.extend(working.body_changed.iter().map(|symbol| ChangedSymbol {
        file: symbol.file.clone(),
        name: symbol.name.clone(),
        kind: symbol.kind.clone(),
        line: symbol.line,
        change: "body_changed".to_string(),
    }));
    changed_symbols.sort();
    changed_symbols.dedup();
    let mut seed_evidence: Vec<SeedEvidence> = changed_symbols
        .iter()
        .map(|symbol| SeedEvidence {
            file: symbol.file.clone(),
            name: symbol.name.clone(),
            kind: symbol.kind.clone(),
            line: symbol.line,
            change: symbol.change.clone(),
            name_resolution_count: None,
        })
        .collect();
    let seed_names: Vec<String> = seed_evidence
        .iter()
        .map(|seed| seed.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut checked_snapshot =
        checked_snapshot_token(store, &repository_root, &working.snapshot_token)?;

    let mut seed_name_resolution_counts = BTreeMap::new();
    for name in &seed_names {
        let count = store
            .definition_count(name)
            .map_err(|_| ChangeImpactError::SnapshotChanged)?;
        if count > 1 {
            seed_name_resolution_counts.insert(name.clone(), count);
        }
    }
    for seed in &mut seed_evidence {
        seed.name_resolution_count = seed_name_resolution_counts.get(&seed.name).copied();
    }

    let mut precision_notes = impact_precision_notes();
    precision_notes.push("focused_tests_do_not_replace_full_gate".into());
    precision_notes
        .push("test_candidates_are_static_and_do_not_prove_execution_or_assertion_coverage".into());
    if !seed_name_resolution_counts.is_empty() {
        precision_notes.push(
            "same_named_seed_definitions_are_candidate_attribution_until_definition_resolved"
                .into(),
        );
    }
    let seed_limit_reason = graph_seed_limit_reason(seed_names.len(), seed_evidence.len());
    let graph_seed_overflow = seed_limit_reason.is_some();
    let graph_had_parent_budget = store.work_budget_depth() > 0;
    let graph_interrupt_before = store.interrupt_source();
    let (graph_total, graph_rows, graph_budget_exhausted) =
        if seed_names.is_empty() || graph_seed_overflow {
            (0, Vec::new(), false)
        } else {
            if seed_evidence.iter().any(|seed| seed.file.ends_with(".rs")) {
                checked_snapshot.rust_crates = rust_crates::bindings(store, &repository_root)?;
                if checked_snapshot
                    .rust_crates
                    .as_ref()
                    .is_none_or(|b| b.registry_limited)
                {
                    precision_notes.push("rust_crate_binding_limit".into());
                }
            }
            let seeds =
                seed_evidence.iter().map(|seed| ImpactTarget {
                    name: &seed.name,
                    definition: (seed.change != "removed" && seed.file.ends_with(".rs"))
                        .then_some((seed.file.as_str(), seed.line, seed.kind.as_str())),
                });
            match store.impact_from_seeds(
                seeds,
                max_depth,
                IMPACT_ROW_LIMIT,
                None,
                checked_snapshot
                    .rust_crates
                    .as_ref()
                    .map_or(&[], |bindings| &bindings.libraries),
            ) {
                Ok((total, rows)) => (total, rows, false),
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::OperationInterrupted
                        && consume_graph_precision_interrupt(
                            store,
                            graph_had_parent_budget,
                            graph_interrupt_before,
                        ) =>
                {
                    precision_notes.push("graph_work_limit".to_string());
                    (0, Vec::new(), true)
                }
                Err(_) => return Err(ChangeImpactError::SnapshotChanged),
            }
        };
    let graph_overflow =
        graph_seed_overflow || graph_budget_exhausted || graph_total > IMPACT_ROW_LIMIT as u32;
    if let Some(reason) = seed_limit_reason {
        precision_notes.push(reason.to_string());
    } else if graph_total > IMPACT_ROW_LIMIT as u32 {
        precision_notes.push("graph_work_limit".to_string());
    }

    let mut impact_grouped: BTreeMap<ImpactGroupKey, ImpactGroupValue> = BTreeMap::new();
    if !graph_overflow {
        for hit in graph_rows {
            let symbol = hit.symbol;
            let key = (
                symbol.file_path.clone(),
                symbol.line_start,
                symbol.name.clone(),
                symbol.kind.clone(),
                symbol.id,
            );
            let entry = impact_grouped
                .entry(key)
                .or_insert_with(|| (symbol, hit.depth, BTreeSet::new()));
            entry.1 = entry.1.min(hit.depth);
            entry.2.extend(
                hit.seed_indices
                    .iter()
                    .map(|&index| seed_evidence[index].clone()),
            );
        }
    }
    let mut tests_by_symbol: BTreeMap<SymbolEvidence, TestCandidate> = BTreeMap::new();
    for changed in &seed_evidence {
        if changed.change == "removed" {
            continue;
        }
        let indexed = store
            .symbols_in_file(&changed.file)
            .map_err(|_| ChangeImpactError::SnapshotChanged)?;
        if let Some(symbol) = indexed.into_iter().find(|symbol| {
            symbol.name == changed.name
                && symbol.kind == changed.kind
                && symbol.line_start == changed.line
                && test_symbol(symbol)
        }) {
            let symbol = symbol_evidence(&symbol);
            tests_by_symbol.insert(
                symbol.clone(),
                TestCandidate {
                    symbol,
                    classification: "direct".to_string(),
                    minimum_depth: Some(0),
                    confidence: "high".to_string(),
                    evidence: vec![TestEvidence {
                        dispatch: None,
                        kind: "changed_test_symbol".to_string(),
                        seed: Some(changed.clone()),
                        component: None,
                    }],
                },
            );
        }
    }

    let mut impacts = Vec::new();
    for (_, (symbol, minimum_depth, seeds)) in impact_grouped {
        let name_collision_count = store
            .definition_count(&symbol.name)
            .map_err(|_| ChangeImpactError::SnapshotChanged)?;
        let evidence = symbol_evidence(&symbol);
        if test_symbol(&symbol) {
            add_graph_test(
                &mut tests_by_symbol,
                &evidence,
                minimum_depth,
                seeds.iter().cloned().map(|seed| TestEvidence {
                    dispatch: None,
                    kind: "graph_seed".to_string(),
                    seed: Some(seed),
                    component: None,
                }),
            );
        }
        impacts.push(ImpactedSymbol {
            name_collision_count,
            edge_precision: visible_precision(&symbol.file_path),
            symbol: evidence,
            minimum_depth,
            seeds: seeds.into_iter().collect(),
        });
    }
    impacts.sort_by(|a, b| {
        (
            a.minimum_depth,
            &a.symbol.file,
            a.symbol.line,
            &a.symbol.name,
            &a.symbol.kind,
        )
            .cmp(&(
                b.minimum_depth,
                &b.symbol.file,
                b.symbol.line,
                &b.symbol.name,
                &b.symbol.kind,
            ))
    });

    let mut crossings = Vec::new();
    for impact in &impacts {
        let impacted_component = component_for_file("", "directory", &impact.symbol.file, 1);
        for seed in &impact.seeds {
            let changed_component = component_for_file("", "directory", &seed.file, 1);
            if changed_component != impacted_component {
                crossings.push(ApiCrossing {
                    seed: seed.clone(),
                    changed_component,
                    impacted: impact.symbol.clone(),
                    impacted_component: impacted_component.clone(),
                    minimum_depth: impact.minimum_depth,
                });
            }
        }
    }
    crossings.sort_by(|a, b| {
        (
            &a.seed.file,
            a.seed.line,
            &a.impacted.file,
            a.impacted.line,
            a.minimum_depth,
        )
            .cmp(&(
                &b.seed.file,
                b.seed.line,
                &b.impacted.file,
                b.impacted.line,
                b.minimum_depth,
            ))
    });

    let mut cli_analysis = None;
    let mut cli_overflow = false;
    if !graph_overflow && seed_evidence.iter().any(|seed| seed.file.ends_with(".rs")) {
        cli_analysis = rust_cli::links(
            store,
            &root_capability,
            &mut checked_snapshot,
            &seed_evidence,
            &impacts,
        )?;
        if let Some(analysis) = &cli_analysis {
            for link in &analysis.links {
                let evidence = TestEvidence {
                    kind: "rust_cli_dispatch".into(),
                    dispatch: Some(link.dispatch.clone()),
                    seed: Some(link.seed.clone()),
                    component: None,
                };
                add_graph_test(&mut tests_by_symbol, &link.test, link.depth, [evidence]);
            }
        } else {
            precision_notes.push("rust_cli_work_limit".into());
            cli_overflow = true;
        }
    }

    let affected_component_names: Vec<String> = changed_symbols
        .iter()
        .map(|symbol| component_for_file("", "directory", &symbol.file, 1))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let keys = component_test_keys(store, &affected_component_names)?;
    let heuristic_overflow = keys.is_none();
    let mut heuristics = keys.unwrap_or_default();
    if heuristic_overflow {
        precision_notes.push("heuristic_work_limit".to_string());
    } else {
        heuristics.retain(|key| {
            if let Some(test) = tests_by_symbol.get_mut(key) {
                test.evidence.push(component_test_evidence(&key.file));
                false
            } else {
                true
            }
        });
    }
    let mut tests: Vec<TestCandidate> = tests_by_symbol.into_values().collect();
    for test in &mut tests {
        test.evidence.sort();
        test.evidence.dedup();
    }
    tests.sort_by(|a, b| {
        let rank = |value: &str| match value {
            "direct" => 0,
            "transitive" => 1,
            _ => 2,
        };
        (
            rank(&a.classification),
            a.minimum_depth.unwrap_or(u32::MAX),
            &a.symbol.file,
            a.symbol.line,
            &a.symbol.name,
        )
            .cmp(&(
                rank(&b.classification),
                b.minimum_depth.unwrap_or(u32::MAX),
                &b.symbol.file,
                b.symbol.line,
                &b.symbol.name,
            ))
    });

    let mut component_counts: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new();
    for symbol in &changed_symbols {
        component_counts
            .entry(component_for_file("", "directory", &symbol.file, 1))
            .or_default()
            .0 += 1;
    }
    for impact in &impacts {
        component_counts
            .entry(component_for_file("", "directory", &impact.symbol.file, 1))
            .or_default()
            .1 += 1;
    }
    for symbol in tests.iter().map(|test| &test.symbol).chain(&heuristics) {
        component_counts
            .entry(component_for_file("", "directory", &symbol.file, 1))
            .or_default()
            .2 += 1;
    }
    let tests_incomplete = graph_overflow || heuristic_overflow || cli_overflow;
    let test_total = tests.len() + heuristics.len();
    let (cursor, visitor) = match output {
        RankedTests::Page(cursor) => (cursor, None),
        RankedTests::Visit(visit) => (None, Some(visit)),
    };
    let offset = cursor.as_ref().map_or(0, |page| page.offset);
    let next_cursor = match cursor {
        Some(page) => page.next(
            store,
            !tests_incomplete && !working.files_truncated && working.skipped_non_utf8_paths == 0,
            (
                repository_root.as_os_str().as_encoded_bytes(),
                &scope,
                git_ref,
                max_depth,
                top,
                &working.baseline_oid,
                &working.head_oid,
                &working.snapshot_token,
                &changed_symbols,
            ),
            &tests,
            &heuristics,
        )?,
        None => None,
    };
    let ranked = tests
        .into_iter()
        .chain(heuristics.into_iter().map(|symbol| TestCandidate {
            evidence: vec![component_test_evidence(&symbol.file)],
            symbol,
            classification: "heuristic".into(),
            minimum_depth: None,
            confidence: "low".into(),
        }));
    let mut tests: Vec<_> = if let Some(visit) = visitor {
        for (index, test) in ranked.enumerate() {
            if index.is_multiple_of(128) && store.work_interrupted() {
                return Err(ChangeImpactError::GitTimeout);
            }
            visit(test);
        }
        Vec::new()
    } else {
        ranked.skip(offset).take(TEST_PAGE_SIZE + 1).collect()
    };
    let components = component_counts
        .into_iter()
        .map(|(component, counts)| ComponentImpact {
            component,
            changed_symbols: counts.0,
            impacted_symbols: counts.1,
            candidate_tests: counts.2,
        })
        .collect::<Vec<_>>();

    #[cfg(test)]
    run_impact_test_hook(ImpactTestStage::BeforeDataVersionRecheck);
    read_snapshot
        .finish()
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    if store
        .data_version()
        .map_err(|_| ChangeImpactError::SnapshotChanged)?
        != data_version_before
    {
        return Err(ChangeImpactError::SnapshotChanged);
    }
    #[cfg(test)]
    run_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck);
    crate::git::validate_working_tree_projection_controlled(
        &repository_root,
        &working.baseline_oid,
        &working.head_oid,
        crate::git::WorkingTreeSnapshotExpectation {
            files: &working.files,
            files_truncated: working.files_truncated,
            skipped_non_utf8_paths: working.skipped_non_utf8_paths,
            token: &working.snapshot_token,
            ignored_path_prefix: None,
        },
        store.request_deadline(),
        Some(&interrupted),
    )?;
    validate_checked_snapshot(
        store,
        &repository_root,
        &checked_snapshot,
        &working.snapshot_token,
    )?;
    root_capability
        .verify()
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;

    if working.skipped_non_utf8_paths > 0 {
        precision_notes.push(format!(
            "non_utf8_changed_paths_skipped:{}",
            working.skipped_non_utf8_paths
        ));
    }
    precision_notes.sort();
    precision_notes.dedup();
    let files = working
        .files
        .iter()
        .map(|file| ChangedFile {
            path: file.path.clone(),
            status: file.status.clone(),
        })
        .collect::<Vec<_>>();
    let files_partial = working.files_truncated || working.skipped_non_utf8_paths > 0;
    let files_truncation_reason = files_partial.then(|| {
        if working.files_truncated {
            "file_limit"
        } else {
            "non_utf8_path"
        }
        .to_string()
    });
    let derived_scope_reason = files_truncation_reason
        .as_deref()
        .map(|reason| format!("changed_file_scope_{reason}"));
    let mut disciplines = classify_disciplines(&files);
    disciplines.scope_incomplete_reason = files_truncation_reason.clone();
    let files_collection = Collection {
        total: working.files_total,
        returned: files.len() as u32,
        truncated: files_partial,
        truncation_reason: files_truncation_reason,
        items: files,
    };
    let impact_collection = if graph_overflow {
        work_limited_collection(Vec::new())
    } else if let Some(reason) = derived_scope_reason.as_deref() {
        incomplete_input_collection(impacts, top, reason, "top_limit")
    } else {
        bounded_collection(impacts, top, "top_limit")
    };
    let crossing_collection = if graph_overflow {
        work_limited_collection(Vec::new())
    } else if let Some(reason) = derived_scope_reason.as_deref() {
        incomplete_input_collection(crossings, 500, reason, "crossing_limit")
    } else {
        bounded_collection(crossings, 500, "crossing_limit")
    };
    let tests_collection = if tests_incomplete {
        tests.truncate(TEST_PAGE_SIZE);
        work_limited_collection(tests)
    } else if let Some(reason) = derived_scope_reason.as_deref() {
        incomplete_input_collection(tests, TEST_PAGE_SIZE, reason, "test_limit")
    } else {
        let mut page = bounded_collection(tests, TEST_PAGE_SIZE, "test_limit");
        page.total = Some(test_total as u32);
        page
    };
    let affected_components_collection = if tests_incomplete {
        let mut retained = components;
        retained.truncate(500);
        work_limited_collection(retained)
    } else if let Some(reason) = derived_scope_reason.as_deref() {
        incomplete_input_collection(components, 500, reason, "component_limit")
    } else {
        bounded_collection(components, 500, "component_limit")
    };
    let symbols_collection = if let Some(reason) = derived_scope_reason.as_deref() {
        incomplete_input_collection(changed_symbols, 50_000, reason, "symbol_limit")
    } else {
        bounded_collection(changed_symbols, 50_000, "symbol_limit")
    };
    let response = ChangeImpactResponse {
        schema_version: 1,
        worktree_files_truncated: working.files_truncated,
        skipped_non_utf8_paths: working.skipped_non_utf8_paths,
        snapshot_token: working.snapshot_token,
        checked_snapshot: Some(checked_snapshot),
        baseline: ImpactBaseline {
            requested_ref: git_ref.to_string(),
            baseline_oid: working.baseline_oid,
            head_oid: working.head_oid,
            includes_worktree: true,
            includes_untracked: true,
        },
        scope: ImpactScope {
            repository_relative_root: scope,
        },
        changes: ImpactChanges {
            files: files_collection,
            symbols: symbols_collection,
        },
        affected_components: affected_components_collection,
        impact: impact_collection,
        api_crossings: crossing_collection,
        tests: tests_collection,
        disciplines,
        limits: ImpactLimits {
            changed_files: crate::git::CHANGE_FILE_LIMIT as u32,
            changed_seeds: CHANGE_SEED_LIMIT as u32,
            graph_rows: IMPACT_ROW_LIMIT as u32,
            impact: top as u32,
            tests: TEST_PAGE_SIZE as u32,
            crossings: 500,
            heuristic_paths: HEURISTIC_PATH_LIMIT as u32,
            max_depth,
        },
        precision_notes,
    };
    if !tests_incomplete && !files_partial {
        if let Some(analysis) = cli_analysis {
            store.rust_cli_cache.publish(analysis);
        }
    }
    Ok((response, next_cursor))
}

fn brief_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[derive(Clone, Copy)]
struct BriefSourceLimit {
    total: Option<u32>,
    omitted: u32,
    exact: bool,
}

fn brief_source_omitted<T>(collection: &Collection<T>, cap: usize) -> BriefSourceLimit {
    let admitted = collection.returned.min(brief_u32(cap));
    match collection.total {
        Some(total) => BriefSourceLimit {
            total: Some(total),
            omitted: total.saturating_sub(admitted),
            exact: true,
        },
        None => BriefSourceLimit {
            total: None,
            omitted: collection
                .returned
                .saturating_sub(admitted)
                .saturating_add(u32::from(collection.truncated)),
            exact: !collection.truncated,
        },
    }
}

fn brief_history_source_limit(
    indexed_total: u32,
    returned: u32,
    skipped_artifacts: u32,
    corpus_truncated: bool,
) -> BriefSourceLimit {
    let exact = skipped_artifacts == 0 && !corpus_truncated;
    BriefSourceLimit {
        total: exact.then_some(indexed_total),
        omitted: indexed_total.saturating_sub(returned),
        exact,
    }
}

fn is_unsafe_display_char(value: char) -> bool {
    value.is_control()
        || matches!(
            value,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Repository-derived strings are data, never instructions. Preserve useful
/// Unicode while making terminal/control direction changes visible and
/// bounding the post-escape representation before JSON serialization.
fn safe_brief_string(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let mut output = String::new();
    let mut piece_starts = Vec::new();
    let mut visible = false;
    let mut truncated = false;
    for character in value.chars() {
        let piece = if is_unsafe_display_char(character) {
            format!("\\u{{{:04X}}}", character as u32)
        } else {
            visible = true;
            character.to_string()
        };
        if output.len().saturating_add(piece.len()) > BRIEF_REPOSITORY_STRING_BYTES {
            truncated = true;
            break;
        }
        piece_starts.push(output.len());
        output.push_str(&piece);
    }
    if !visible {
        return None;
    }
    if truncated {
        while output.len().saturating_add(3) > BRIEF_REPOSITORY_STRING_BYTES {
            output.truncate(piece_starts.pop().unwrap_or(0));
        }
        output.push_str("...");
    }
    Some(output)
}

fn brief_seed(seed: &SeedEvidence) -> Option<BriefSeed> {
    Some(BriefSeed {
        file: safe_brief_string(&seed.file)?,
        name: safe_brief_string(&seed.name)?,
        kind: safe_brief_string(&seed.kind)?,
        line: seed.line,
        change: safe_brief_string(&seed.change)?,
        name_resolution_count: seed.name_resolution_count,
    })
}

fn brief_symbol(symbol: &SymbolEvidence) -> Option<BriefSymbol> {
    Some(BriefSymbol {
        file: safe_brief_string(&symbol.file)?,
        name: safe_brief_string(&symbol.name)?,
        kind: safe_brief_string(&symbol.kind)?,
        line: symbol.line,
    })
}

fn brief_test_evidence(evidence: &TestEvidence) -> Option<BriefTestEvidence> {
    Some(BriefTestEvidence {
        kind: safe_brief_string(&evidence.kind)?,
        seed: match evidence.seed.as_ref() {
            Some(seed) => Some(brief_seed(seed)?),
            None => None,
        },
        component: match evidence.component.as_deref() {
            Some(component) => Some(safe_brief_string(component)?),
            None => None,
        },
    })
}

fn brief_disciplines(
    disciplines: &ImpactDisciplines,
    change_impact_file_count: u32,
) -> BriefDisciplines {
    let mut detected_unsafe_omitted = 0u32;
    let detected = disciplines
        .detected
        .iter()
        .filter_map(|discipline| {
            let (Some(name), Some(basis)) = (
                safe_brief_string(&discipline.name),
                safe_brief_string(&discipline.basis),
            ) else {
                detected_unsafe_omitted = detected_unsafe_omitted.saturating_add(1);
                return None;
            };
            Some(BriefDisciplineSignal {
                name,
                basis,
                file_count: discipline.file_count,
            })
        })
        .collect();
    let unclassified_count = brief_u32(disciplines.unclassified.len())
        .saturating_add(disciplines.unclassified_omitted.unwrap_or(0));

    BriefDisciplines {
        change_impact_file_count,
        detected,
        detected_unsafe_omitted,
        unclassified_count,
        scope_incomplete_reason: disciplines
            .scope_incomplete_reason
            .as_deref()
            .and_then(safe_brief_string),
        note: BRIEF_DISCIPLINE_NOTE.to_string(),
    }
}

fn brief_history_terms(changes: &ImpactChanges) -> Vec<String> {
    const STOP_WORDS: &[&str] = &[
        "added",
        "body",
        "change",
        "changed",
        "code",
        "file",
        "files",
        "main",
        "removed",
        "signature",
        "source",
        "src",
        "test",
        "tests",
    ];
    fn add_terms(value: &str, seen: &mut BTreeSet<String>, output: &mut Vec<String>) {
        for part in
            value.split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        {
            let term = part.to_ascii_lowercase();
            if !(3..=64).contains(&term.len())
                || STOP_WORDS.binary_search(&term.as_str()).is_ok()
                || !seen.insert(term.clone())
            {
                continue;
            }
            output.push(term);
            if output.len() == BRIEF_HISTORY_TERM_LIMIT {
                return;
            }
        }
    }

    let mut symbols = changes
        .symbols
        .items
        .iter()
        .take(BRIEF_CHANGED_SYMBOL_LIMIT)
        .collect::<Vec<_>>();
    symbols.sort_by(|left, right| {
        (&left.file, &left.name, left.line, &left.kind, &left.change).cmp(&(
            &right.file,
            &right.name,
            right.line,
            &right.kind,
            &right.change,
        ))
    });
    let mut seen = BTreeSet::new();
    let mut terms = Vec::new();
    for symbol in symbols {
        add_terms(&symbol.name, &mut seen, &mut terms);
        if terms.len() == BRIEF_HISTORY_TERM_LIMIT {
            return terms;
        }
    }
    let mut paths = changes
        .files
        .items
        .iter()
        .take(BRIEF_CHANGED_FILE_LIMIT)
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths.dedup();
    for path in paths {
        add_terms(path, &mut seen, &mut terms);
        if terms.len() == BRIEF_HISTORY_TERM_LIMIT {
            break;
        }
    }
    terms
}

fn brief_history_terms_scope_incomplete(changes: &ImpactChanges) -> bool {
    changes.files.truncated
        || changes.files.total.is_none()
        || changes.symbols.truncated
        || changes.symbols.total.is_none()
}

fn brief_history_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn brief_engrams(
    store: &Store,
    changes: &ImpactChanges,
    notes: &mut Vec<String>,
) -> Option<(BriefCollection<BriefEngram>, BriefOmissionCount)> {
    let (selection, omitted) = crate::engram::Selection::for_context(
        &[],
        changes.files.items.iter().map(|file| file.path.clone()),
        changes
            .symbols
            .items
            .iter()
            .map(|symbol| symbol.name.clone()),
        crate::engram::DEFAULT_TOP,
    );
    let selectors_omitted = omitted.changed_paths + omitted.changed_symbols + omitted.invalid;
    let incomplete = selectors_omitted != 0 || brief_history_terms_scope_incomplete(changes);
    if selection.is_empty() && !incomplete {
        return None;
    }
    let packet = crate::engram::select_for_brief(store, &selection);
    match packet.project.status {
        "absent" => return None,
        "ok" | "not_requested" => {}
        status => notes.push(format!("engram_source_unavailable:{status}")),
    }
    let counts = packet.counts;
    if incomplete {
        notes.push("engram_selection_scope_incomplete".into());
    }
    for (reason, count) in [
        ("selectors_omitted", brief_u32(selectors_omitted)),
        ("needs_reverify", counts.needs_reverify),
        ("anchor_checks_skipped", counts.anchor_checks_skipped),
        ("capped", counts.capped),
    ] {
        if count > 0 {
            notes.push(format!("engram_{reason}:{count}"));
        }
    }
    let exact = !incomplete && !counts.truncated && packet.project.status == "ok";
    if counts.matched == 0 && exact {
        return None;
    }
    Some(safe_brief_collection(
        packet.engrams.into_iter().map(|view| {
            Some(BriefEngram {
                id: safe_brief_string(&view.id)?,
                path: crate::engram::PROJECT_LESSONS_PATH,
                line: view.source.line,
                status: "verified",
            })
        }),
        BriefSourceLimit {
            total: exact.then_some(counts.matched),
            omitted: counts.matched.saturating_sub(counts.returned),
            exact,
        },
    ))
}

fn sync_brief_counts(packet: &mut BriefPacket) {
    packet.changes.files.returned = brief_u32(packet.changes.files.items.len());
    packet.changes.symbols.returned = brief_u32(packet.changes.symbols.items.len());
    packet.callers.returned = brief_u32(packet.callers.items.len());
    packet.api_crossings.returned = brief_u32(packet.api_crossings.items.len());
    packet.tests.returned = brief_u32(packet.tests.items.len());
    packet.citations.returned = brief_u32(packet.citations.items.len());
    if let Some(engrams) = packet.engrams.as_mut() {
        engrams.returned = brief_u32(engrams.items.len());
    }
    packet.history.total = packet.citations.total;
    packet.history.returned = packet.citations.returned;
}

#[derive(Clone, Copy)]
enum BriefSection {
    Changes,
    Engrams,
    ApiCrossings,
    Callers,
    Tests,
    History,
}

fn brief_priority(role: BriefRole) -> &'static [BriefSection] {
    match role {
        BriefRole::Planner => &[
            BriefSection::Changes,
            BriefSection::Engrams,
            BriefSection::ApiCrossings,
            BriefSection::Callers,
            BriefSection::History,
            BriefSection::Tests,
        ],
        BriefRole::Executor => &[
            BriefSection::Changes,
            BriefSection::ApiCrossings,
            BriefSection::Tests,
            BriefSection::Callers,
            BriefSection::History,
        ],
        BriefRole::Auditor => &[
            BriefSection::Tests,
            BriefSection::ApiCrossings,
            BriefSection::Callers,
            BriefSection::Changes,
            BriefSection::History,
        ],
    }
}

fn remove_brief_candidate(packet: &mut BriefPacket) -> bool {
    for section in brief_priority(packet.role).iter().rev() {
        let removed = match section {
            BriefSection::Engrams => {
                let Some((engrams, omitted)) =
                    packet.engrams.as_mut().zip(packet.omitted.engrams.as_mut())
                else {
                    continue;
                };
                if engrams.items.pop().is_some() {
                    omitted.budget += 1;
                    true
                } else {
                    false
                }
            }
            BriefSection::Changes => {
                if packet.changes.files.items.len() > packet.changes.symbols.items.len() {
                    packet.changes.files.items.pop();
                    packet.omitted.changed_files.budget =
                        packet.omitted.changed_files.budget.saturating_add(1);
                    true
                } else if packet.changes.symbols.items.pop().is_some() {
                    packet.omitted.changed_symbols.budget =
                        packet.omitted.changed_symbols.budget.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            BriefSection::Callers => {
                if packet.callers.items.pop().is_some() {
                    packet.omitted.callers.budget = packet.omitted.callers.budget.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            BriefSection::ApiCrossings => {
                if packet.api_crossings.items.pop().is_some() {
                    packet.omitted.api_crossings.budget =
                        packet.omitted.api_crossings.budget.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            BriefSection::Tests => {
                if packet.tests.items.pop().is_some() {
                    packet.omitted.tests.budget = packet.omitted.tests.budget.saturating_add(1);
                    true
                } else {
                    false
                }
            }
            BriefSection::History => {
                if packet.citations.items.pop().is_some() {
                    packet.omitted.history_citations.budget =
                        packet.omitted.history_citations.budget.saturating_add(1);
                    true
                } else {
                    false
                }
            }
        };
        if removed {
            sync_brief_counts(packet);
            return true;
        }
    }
    false
}

fn clear_brief_candidates(packet: &mut BriefPacket) {
    packet.omitted.changed_files.budget = packet
        .omitted
        .changed_files
        .budget
        .saturating_add(brief_u32(packet.changes.files.items.len()));
    packet.omitted.changed_symbols.budget = packet
        .omitted
        .changed_symbols
        .budget
        .saturating_add(brief_u32(packet.changes.symbols.items.len()));
    packet.omitted.callers.budget = packet
        .omitted
        .callers
        .budget
        .saturating_add(brief_u32(packet.callers.items.len()));
    packet.omitted.api_crossings.budget = packet
        .omitted
        .api_crossings
        .budget
        .saturating_add(brief_u32(packet.api_crossings.items.len()));
    packet.omitted.tests.budget = packet
        .omitted
        .tests
        .budget
        .saturating_add(brief_u32(packet.tests.items.len()));
    packet.omitted.history_citations.budget = packet
        .omitted
        .history_citations
        .budget
        .saturating_add(brief_u32(packet.citations.items.len()));
    if let Some((engrams, omitted)) = packet.engrams.as_mut().zip(packet.omitted.engrams.as_mut()) {
        omitted.budget += brief_u32(engrams.items.len());
        engrams.items.clear();
    }
    packet.changes.files.items.clear();
    packet.changes.symbols.items.clear();
    packet.callers.items.clear();
    packet.api_crossings.items.clear();
    packet.tests.items.clear();
    packet.citations.items.clear();
    sync_brief_counts(packet);
}

fn stabilize_brief_budget(
    packet: &mut BriefPacket,
    envelope_sizer: &BriefEnvelopeSizer<'_>,
) -> Result<u32, BriefError> {
    for _ in 0..32 {
        let bytes = envelope_sizer(packet)?;
        let tokens = brief_u32(bytes.saturating_add(3) / 4);
        let bytes = brief_u32(bytes);
        if packet.budget.final_envelope_bytes == bytes && packet.budget.estimated_tokens == tokens {
            return Ok(tokens);
        }
        packet.budget.final_envelope_bytes = bytes;
        packet.budget.estimated_tokens = tokens;
    }
    Err(BriefError::Serialization)
}

fn minimum_brief_tokens(
    packet: &BriefPacket,
    envelope_sizer: &BriefEnvelopeSizer<'_>,
) -> Result<u32, BriefError> {
    let mut minimum = packet.clone();
    clear_brief_candidates(&mut minimum);
    minimum.budget.minimum_tokens = 0;
    for _ in 0..32 {
        let tokens = stabilize_brief_budget(&mut minimum, envelope_sizer)?;
        if minimum.budget.minimum_tokens == tokens {
            return Ok(tokens);
        }
        minimum.budget.minimum_tokens = tokens;
    }
    Err(BriefError::Serialization)
}

fn apply_brief_budget(
    mut packet: BriefPacket,
    envelope_sizer: &BriefEnvelopeSizer<'_>,
) -> Result<BriefPacket, BriefError> {
    let minimum_tokens = minimum_brief_tokens(&packet, envelope_sizer)?;
    if packet.budget.requested_tokens < minimum_tokens {
        return Err(BriefError::BudgetTooSmall { minimum_tokens });
    }
    packet.budget.minimum_tokens = minimum_tokens;
    let mut estimated = stabilize_brief_budget(&mut packet, envelope_sizer)?;
    while estimated > packet.budget.requested_tokens {
        if !remove_brief_candidate(&mut packet) {
            return Err(BriefError::BudgetTooSmall { minimum_tokens });
        }
        estimated = stabilize_brief_budget(&mut packet, envelope_sizer)?;
    }
    Ok(packet)
}

fn safe_brief_collection<T>(
    candidates: impl IntoIterator<Item = Option<T>>,
    source_limit: BriefSourceLimit,
) -> (BriefCollection<T>, BriefOmissionCount) {
    let mut unsafe_content = 0u32;
    let items = candidates
        .into_iter()
        .filter_map(|candidate| match candidate {
            Some(candidate) => Some(candidate),
            None => {
                unsafe_content = unsafe_content.saturating_add(1);
                None
            }
        })
        .collect::<Vec<_>>();
    (
        BriefCollection {
            total: source_limit.total,
            returned: brief_u32(items.len()),
            items,
        },
        BriefOmissionCount {
            source_limit: source_limit.omitted,
            source_limit_exact: source_limit.exact,
            unsafe_content,
            budget: 0,
        },
    )
}

pub fn validate_brief_request(since: &str, budget_tokens: u32) -> Result<(), BriefError> {
    if since.is_empty()
        || since.len() > 1_024
        || since.starts_with('-')
        || since.contains('\0')
        || !(BRIEF_MIN_BUDGET_TOKENS..=BRIEF_MAX_BUDGET_TOKENS).contains(&budget_tokens)
    {
        return Err(BriefError::InvalidArguments);
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum BriefFailure {
    HistoryStale,
    Query(BriefError),
}

impl From<BriefError> for BriefFailure {
    fn from(error: BriefError) -> Self {
        Self::Query(error)
    }
}

impl From<ChangeImpactError> for BriefFailure {
    fn from(error: ChangeImpactError) -> Self {
        Self::Query(error.into())
    }
}

/// Build one deterministic, revision-bound context packet. The caller supplies
/// the exact MCP result-envelope sizer so admission accounts for protocol
/// escaping and duplication without coupling the query layer to MCP framing.
pub fn brief(
    store: &Store,
    requested_root: &Path,
    since: &str,
    role: BriefRole,
    budget_tokens: u32,
    envelope_sizer: &BriefEnvelopeSizer<'_>,
) -> Result<BriefPacket, BriefError> {
    brief_detailed(
        store,
        requested_root,
        since,
        role,
        budget_tokens,
        envelope_sizer,
        BriefTarget::Context,
    )
    .map_err(|error| match error {
        BriefFailure::HistoryStale => BriefError::IndexStale,
        BriefFailure::Query(error) => error,
    })
}

pub(crate) enum BriefTarget {
    Context,
    Standalone,
}

pub(crate) fn brief_detailed(
    store: &Store,
    requested_root: &Path,
    since: &str,
    role: BriefRole,
    budget_tokens: u32,
    envelope_sizer: &BriefEnvelopeSizer<'_>,
    target: BriefTarget,
) -> Result<BriefPacket, BriefFailure> {
    validate_brief_request(since, budget_tokens)?;
    let requested_root = requested_root
        .canonicalize()
        .map_err(|_| BriefError::RootMismatch)?;
    let impact = change_impact(store, &requested_root, since, 3, BRIEF_CALLER_LIMIT)?;
    let repository_root = owning_repository(&requested_root).ok_or(BriefError::RootMismatch)?;
    let root_capability = crate::bounded_fs::RootCapability::open(&repository_root)
        .map_err(|_| BriefError::SnapshotChanged)?;
    let checked = impact
        .checked_snapshot
        .clone()
        .ok_or(BriefError::SnapshotChanged)?;
    match checked.history_freshness {
        crate::indexer::ProjectHistoryFreshness::Stale => return Err(BriefFailure::HistoryStale),
        crate::indexer::ProjectHistoryFreshness::SnapshotChanged => {
            return Err(BriefError::SnapshotChanged.into())
        }
        crate::indexer::ProjectHistoryFreshness::Fresh
        | crate::indexer::ProjectHistoryFreshness::Incomplete => {}
    }

    let terms = brief_history_terms(&impact.changes);
    let history_terms_scope_incomplete = brief_history_terms_scope_incomplete(&impact.changes);
    let query = brief_history_query(&terms);
    let history_source_limit;
    let mut raw_history = Vec::new();
    let query_performed = !terms.is_empty();
    if query_performed {
        let response = history(store, &query, None, BRIEF_HISTORY_LIMIT as u32)
            .map_err(|_| BriefError::IndexStale)?;
        match response.freshness {
            "stale" => return Err(BriefFailure::HistoryStale),
            "snapshot_changed" => return Err(BriefError::SnapshotChanged.into()),
            _ => {}
        }
        history_source_limit = brief_history_source_limit(
            response.indexed_total,
            response.count,
            response.skipped_artifacts,
            response.corpus_truncated,
        );
        raw_history = response.observed;
    } else {
        history_source_limit = BriefSourceLimit {
            total: Some(0),
            omitted: 0,
            exact: true,
        };
    }

    let mut precision_notes = impact.precision_notes.clone();
    let (engrams, omitted_engrams) = match (role, target) {
        (BriefRole::Planner, BriefTarget::Standalone) => {
            brief_engrams(store, &impact.changes, &mut precision_notes).unzip()
        }
        _ => (None, None),
    };

    #[cfg(test)]
    run_brief_test_hook();
    validate_change_impact_snapshot(store, &repository_root, &impact, store.request_deadline())?;
    root_capability
        .verify()
        .map_err(|_| BriefError::SnapshotChanged)?;

    let file_source_limit = brief_source_omitted(&impact.changes.files, BRIEF_CHANGED_FILE_LIMIT);
    let (files, omitted_files) = safe_brief_collection(
        impact
            .changes
            .files
            .items
            .iter()
            .take(BRIEF_CHANGED_FILE_LIMIT)
            .map(|file| {
                Some(BriefChangedFile {
                    path: safe_brief_string(&file.path)?,
                    status: safe_brief_string(&file.status)?,
                })
            }),
        file_source_limit,
    );

    let symbol_source_limit =
        brief_source_omitted(&impact.changes.symbols, BRIEF_CHANGED_SYMBOL_LIMIT);
    let (symbols, omitted_symbols) = safe_brief_collection(
        impact
            .changes
            .symbols
            .items
            .iter()
            .take(BRIEF_CHANGED_SYMBOL_LIMIT)
            .map(|symbol| {
                Some(BriefChangedSymbol {
                    file: safe_brief_string(&symbol.file)?,
                    name: safe_brief_string(&symbol.name)?,
                    kind: safe_brief_string(&symbol.kind)?,
                    line: symbol.line,
                    change: safe_brief_string(&symbol.change)?,
                })
            }),
        symbol_source_limit,
    );

    let caller_source_limit = brief_source_omitted(&impact.impact, BRIEF_CALLER_LIMIT);
    let (callers, omitted_callers) = safe_brief_collection(
        impact
            .impact
            .items
            .iter()
            .take(BRIEF_CALLER_LIMIT)
            .map(|caller| {
                Some(BriefCaller {
                    file: safe_brief_string(&caller.symbol.file)?,
                    name: safe_brief_string(&caller.symbol.name)?,
                    kind: safe_brief_string(&caller.symbol.kind)?,
                    line: caller.symbol.line,
                    minimum_depth: caller.minimum_depth,
                    seed_total: brief_u32(caller.seeds.len()),
                    seeds_truncated: caller.seeds.len() > BRIEF_CALLER_SEED_LIMIT,
                    seeds: caller
                        .seeds
                        .iter()
                        .take(BRIEF_CALLER_SEED_LIMIT)
                        .map(brief_seed)
                        .collect::<Option<Vec<_>>>()?,
                    name_collision_count: caller.name_collision_count,
                    edge_precision: caller.edge_precision.clone(),
                })
            }),
        caller_source_limit,
    );

    let crossing_source_limit =
        brief_source_omitted(&impact.api_crossings, BRIEF_API_CROSSING_LIMIT);
    let (api_crossings, omitted_api_crossings) = safe_brief_collection(
        impact
            .api_crossings
            .items
            .iter()
            .take(BRIEF_API_CROSSING_LIMIT)
            .map(|crossing| {
                Some(BriefApiCrossing {
                    seed: brief_seed(&crossing.seed)?,
                    changed_component: safe_brief_string(&crossing.changed_component)?,
                    impacted: brief_symbol(&crossing.impacted)?,
                    impacted_component: safe_brief_string(&crossing.impacted_component)?,
                    minimum_depth: crossing.minimum_depth,
                })
            }),
        crossing_source_limit,
    );

    let test_source_limit = brief_source_omitted(&impact.tests, BRIEF_TEST_LIMIT);
    let (tests, omitted_tests) = safe_brief_collection(
        impact
            .tests
            .items
            .iter()
            .take(BRIEF_TEST_LIMIT)
            .map(|test| {
                Some(BriefTest {
                    file: safe_brief_string(&test.symbol.file)?,
                    name: safe_brief_string(&test.symbol.name)?,
                    kind: safe_brief_string(&test.symbol.kind)?,
                    line: test.symbol.line,
                    classification: safe_brief_string(&test.classification)?,
                    minimum_depth: test.minimum_depth,
                    confidence: safe_brief_string(&test.confidence)?,
                    evidence_total: brief_u32(test.evidence.len()),
                    evidence_truncated: test.evidence.len() > BRIEF_TEST_EVIDENCE_LIMIT,
                    evidence: test
                        .evidence
                        .iter()
                        .take(BRIEF_TEST_EVIDENCE_LIMIT)
                        .map(brief_test_evidence)
                        .collect::<Option<Vec<_>>>()?,
                })
            }),
        test_source_limit,
    );

    raw_history.sort_by(|left, right| {
        left.score
            .total_cmp(&right.score)
            .then_with(|| left.path.cmp(&right.path))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    let (citations, omitted_history) = safe_brief_collection(
        raw_history
            .into_iter()
            .take(BRIEF_HISTORY_LIMIT)
            .enumerate()
            .map(|(index, hit)| {
                let matched_terms = hit
                    .matched_terms
                    .iter()
                    .filter_map(|term| safe_brief_string(term))
                    .take(BRIEF_HISTORY_TERM_LIMIT)
                    .collect::<Vec<_>>();
                if matched_terms.is_empty() {
                    return None;
                }
                Some(BriefHistoryCitation {
                    path: safe_brief_string(&hit.path)?,
                    kind: safe_brief_string(&hit.kind)?,
                    matched_terms,
                    rank: brief_u32(index.saturating_add(1)),
                })
            }),
        history_source_limit,
    );

    let structural_token =
        safe_brief_string(&checked.structural_worktree_token).ok_or(BriefError::SnapshotChanged)?;
    let history_token =
        safe_brief_string(&checked.history_inventory_token).ok_or(BriefError::SnapshotChanged)?;
    let disciplines = brief_disciplines(&impact.disciplines, impact.changes.files.returned);
    if history_terms_scope_incomplete {
        precision_notes.push("history_query_scope_incomplete".to_string());
    }
    if checked.history_freshness == crate::indexer::ProjectHistoryFreshness::Incomplete {
        precision_notes.push("history_index_incomplete".to_string());
    }
    precision_notes.sort();
    precision_notes.dedup();
    let citations_total = citations.total;
    let citations_returned = citations.returned;
    let packet = BriefPacket {
        schema_version: 1,
        repository_content_untrusted: true,
        role,
        freshness: BriefFreshness {
            structural: BriefFreshnessState {
                status: "fresh".to_string(),
                checked_token: structural_token,
            },
            history: BriefFreshnessState {
                status: checked.history_freshness.as_str().to_string(),
                checked_token: history_token,
            },
        },
        baseline: BriefBaseline {
            requested_ref: safe_brief_string(&impact.baseline.requested_ref)
                .ok_or(BriefError::InvalidRef)?,
            baseline_oid: impact.baseline.baseline_oid,
            head_oid: impact.baseline.head_oid,
            includes_worktree: impact.baseline.includes_worktree,
            includes_untracked: impact.baseline.includes_untracked,
        },
        scope: BriefScope {
            repository_relative_root: safe_brief_string(&impact.scope.repository_relative_root)
                .ok_or(BriefError::RootMismatch)?,
        },
        budget: BriefBudget {
            requested_tokens: budget_tokens,
            estimated_tokens: 0,
            final_envelope_bytes: 0,
            minimum_tokens: 0,
            bytes_per_token: 4,
        },
        changes: BriefChanges { files, symbols },
        disciplines,
        callers,
        api_crossings,
        tests,
        history: BriefHistory {
            query_terms: terms,
            query_performed,
            empty_reason: (!query_performed).then(|| {
                if history_terms_scope_incomplete {
                    "changed_term_scope_incomplete".to_string()
                } else {
                    "no_eligible_changed_terms".to_string()
                }
            }),
            total: citations_total,
            returned: citations_returned,
        },
        citations,
        engrams,
        omitted: BriefOmitted {
            changed_files: omitted_files,
            changed_symbols: omitted_symbols,
            callers: omitted_callers,
            api_crossings: omitted_api_crossings,
            tests: omitted_tests,
            history_citations: omitted_history,
            engrams: omitted_engrams,
        },
        limits: BriefLimits {
            changed_files: BRIEF_CHANGED_FILE_LIMIT as u32,
            changed_symbols: BRIEF_CHANGED_SYMBOL_LIMIT as u32,
            callers: BRIEF_CALLER_LIMIT as u32,
            caller_seeds: BRIEF_CALLER_SEED_LIMIT as u32,
            api_crossings: BRIEF_API_CROSSING_LIMIT as u32,
            tests: BRIEF_TEST_LIMIT as u32,
            test_evidence: BRIEF_TEST_EVIDENCE_LIMIT as u32,
            history_citations: BRIEF_HISTORY_LIMIT as u32,
            history_terms: BRIEF_HISTORY_TERM_LIMIT as u32,
            impact_depth: 3,
        },
        precision_notes,
    };
    apply_brief_budget(packet, envelope_sizer).map_err(Into::into)
}

pub fn dependency_cycles(
    store: &Store,
    language: Option<&str>,
    min_size: u32,
) -> rusqlite::Result<DependencyCyclesResponse> {
    dependency_cycles_with_limits(store, language, min_size, None, None)
}

pub fn dependency_cycles_bounded(
    store: &Store,
    language: Option<&str>,
    min_size: u32,
    top: u32,
) -> rusqlite::Result<DependencyCyclesResponse> {
    dependency_cycles_with_limits(
        store,
        language,
        min_size,
        Some(top.max(1)),
        Some(DEPENDENCY_CYCLES_MEMBER_LIMIT),
    )
}

fn dependency_cycles_with_limits(
    store: &Store,
    language: Option<&str>,
    min_size: u32,
    row_limit: Option<u32>,
    member_limit: Option<u32>,
) -> rusqlite::Result<DependencyCyclesResponse> {
    let min_size = min_size.max(2);
    let (cycles, truncated) = store.dependency_cycles(language, min_size as usize)?;
    Ok(format_dependency_cycles(
        language,
        min_size,
        cycles,
        truncated,
        row_limit,
        member_limit,
    ))
}

fn format_dependency_cycles(
    language: Option<&str>,
    min_size: u32,
    cycles: Vec<Vec<String>>,
    graph_truncated: bool,
    row_limit: Option<u32>,
    member_limit: Option<u32>,
) -> DependencyCyclesResponse {
    let total = (!graph_truncated).then(|| u32::try_from(cycles.len()).unwrap_or(u32::MAX));
    let total_members = (!graph_truncated).then(|| {
        cycles.iter().fold(0u32, |count, cycle| {
            count.saturating_add(u32::try_from(cycle.len()).unwrap_or(u32::MAX))
        })
    });
    let row_limit_usize = row_limit
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
        .unwrap_or(usize::MAX);
    let member_limit_usize = member_limit
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
        .unwrap_or(usize::MAX);
    let mut selected = Vec::new();
    let mut returned_members = 0usize;
    let mut output_reason = None;
    if !graph_truncated {
        for cycle in cycles {
            if selected.len() >= row_limit_usize {
                output_reason = Some("top");
                break;
            }
            if cycle.len() > member_limit_usize.saturating_sub(returned_members) {
                output_reason = Some("member_limit");
                break;
            }
            returned_members = returned_members.saturating_add(cycle.len());
            selected.push(cycle);
        }
    }
    let count = u32::try_from(selected.len()).unwrap_or(u32::MAX);
    let truncated = graph_truncated || total.is_some_and(|value| count < value);
    let truncation_reason = if graph_truncated {
        Some("graph_work_limit")
    } else {
        output_reason
    };
    let mut precision_notes = vec![
        "cycles_are_syntactic_import_graph_sccs_not_runtime_dependency_proof".to_string(),
        "every_returned_cycle_contains_its_complete_scc_membership".to_string(),
        "imports_resolve_by_leaf_name_within_one_language_family_so_a_same_named_symbol_can_add_an_edge"
            .to_string(),
    ];
    if graph_truncated {
        precision_notes.push(
            "cycle_detection_was_skipped_because_the_import_graph_exceeded_its_work_limit"
                .to_string(),
        );
    } else if output_reason == Some("member_limit") {
        precision_notes.push(
            "next_complete_scc_was_omitted_instead_of_returning_partial_membership".to_string(),
        );
    }
    DependencyCyclesResponse {
        language: language.map(String::from),
        total,
        count,
        min_size,
        returned_members: u32::try_from(returned_members).unwrap_or(u32::MAX),
        total_members,
        cycles: selected,
        truncated,
        truncation_reason,
        graph_truncated,
        row_limit,
        member_limit,
        precision_notes,
    }
}

pub fn centrality(
    store: &Store,
    prefix: Option<&str>,
    language: Option<&str>,
    kind: Option<&str>,
    top: u32,
) -> rusqlite::Result<CentralityResponse> {
    let top = top.max(1);
    let (total, raw) = store.centrality_bounded(prefix, language, kind, top)?;
    let results: Vec<CentralityHit> = raw
        .into_iter()
        .map(|(s, in_degree, name_collision)| CentralityHit {
            name: s.name,
            kind: s.kind,
            file: s.file_path,
            line: s.line_start,
            in_degree,
            name_collision,
            signature: s.signature,
            decorators: s.decorators,
        })
        .collect();
    let count = u32::try_from(results.len()).unwrap_or(u32::MAX);
    Ok(CentralityResponse {
        total,
        count,
        truncated: total > count,
        prefix: prefix.map(String::from),
        language: language.map(String::from),
        kind: kind.map(String::from),
        top,
        results,
        precision_notes: vec![
            "in_degree_counts_distinct_syntactic_caller_symbols_not_call_sites".to_string(),
            "name_based_resolution_can_pool_same_named_definitions".to_string(),
            "ranking_does_not_prove_runtime_importance".to_string(),
        ],
    })
}

pub fn callers(
    store: &Store,
    name: &str,
    language: Option<&str>,
    edge_kind: Option<&str>,
    row_limit: Option<u32>,
) -> rusqlite::Result<CallersResponse> {
    let selected_edge_kind = edge_kind.unwrap_or("calls");
    let (total, symbols) = match row_limit {
        Some(limit) => store.callers_of_bounded(
            name,
            language,
            edge_kind,
            usize::try_from(limit).unwrap_or(usize::MAX),
        )?,
        None => {
            let symbols = store.callers_of(name, language, edge_kind)?;
            let total = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
            (total, symbols)
        }
    };
    let callers: Vec<SymbolHit> = symbols.into_iter().map(symbol_hit_with_precision).collect();
    let count = u32::try_from(callers.len()).unwrap_or(u32::MAX);
    Ok(CallersResponse {
        target: name.to_string(),
        edge_kind: selected_edge_kind.to_string(),
        language: language.map(String::from),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        name_collision: store.definition_count(name)?,
        callers,
        precision_notes: edge_query_precision_notes(selected_edge_kind),
    })
}

pub fn callees(
    store: &Store,
    name: &str,
    language: Option<&str>,
    edge_kind: Option<&str>,
    file: Option<&str>,
    line: Option<u32>,
    row_limit: Option<u32>,
) -> rusqlite::Result<CalleesResponse> {
    let row_limit = row_limit.map(|limit| limit.max(1));
    let selected_edge_kind = edge_kind.unwrap_or("calls");
    let (name_collision, candidate_total, candidates) = match row_limit {
        Some(limit) => {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            if file.is_none() && line.is_none() {
                let (total, candidates) =
                    store.search_symbols_bounded(name, None, language, None, None, limit)?;
                (total, total, candidates)
            } else {
                let (name_collision, _) =
                    store.search_symbols_bounded(name, None, language, None, None, 0)?;
                let (candidate_total, candidates) =
                    store.search_symbols_bounded(name, None, language, file, line, limit)?;
                (name_collision, candidate_total, candidates)
            }
        }
        None => {
            let mut candidates = store.search_symbols(name, None, language)?;
            let name_collision = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
            candidates.retain(|symbol| {
                file.is_none_or(|file| symbol.file_path == file)
                    && line.is_none_or(|line| symbol.line_start == line)
            });
            let candidate_total = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
            (name_collision, candidate_total, candidates)
        }
    };
    let match_status = match candidate_total {
        0 => CalleesMatchStatus::NotFound,
        1 => CalleesMatchStatus::Matched,
        _ => CalleesMatchStatus::Ambiguous,
    };
    let matched = if candidate_total == 1 {
        candidates.first()
    } else {
        None
    };
    let edge_precision = matched.as_ref().map(|s| lang_precision(&s.file_path));
    let (total, edges) = if let Some(sym) = matched {
        match row_limit {
            Some(limit) => store.callees_of_bounded(
                sym.id,
                edge_kind,
                usize::try_from(limit).unwrap_or(usize::MAX),
            )?,
            None => {
                let edges = store.callees_of(sym.id, edge_kind)?;
                let total = u32::try_from(edges.len()).unwrap_or(u32::MAX);
                (total, edges)
            }
        }
    } else {
        (0, Vec::new())
    };
    let callees: Vec<CalleesEntry> = edges
        .into_iter()
        .map(|(name, line)| CalleesEntry { name, line })
        .collect();
    let count = u32::try_from(callees.len()).unwrap_or(u32::MAX);
    let candidate_count = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
    Ok(CalleesResponse {
        symbol: name.to_string(),
        edge_kind: selected_edge_kind.to_string(),
        language: language.map(String::from),
        file: file.map(String::from),
        line,
        match_status,
        name_collision,
        candidate_total,
        candidate_count,
        candidates_truncated: row_limit.is_some() && candidate_total > candidate_count,
        matched: matched.cloned().map(SymbolHit::from),
        candidates: candidates.into_iter().map(SymbolHit::from).collect(),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        callees,
        edge_precision,
        precision_notes: edge_query_precision_notes(selected_edge_kind),
    })
}

pub fn explain(
    store: &Store,
    name: &str,
    language: Option<&str>,
) -> rusqlite::Result<ExplainResponse> {
    let symbols = store.search_symbols(name, None, language)?;
    let (match_status, selected) = match symbols.as_slice() {
        [] => (ExplainMatchStatus::NotFound, None),
        [symbol] => (ExplainMatchStatus::Matched, Some(symbol)),
        _ => (ExplainMatchStatus::Ambiguous, None),
    };
    let precision = selected.map(|symbol| lang_precision(&symbol.file_path));

    let caller_count = store.callers_of(name, language, None)?.len() as u32;
    let callee_count = if let Some(symbol) = selected {
        Some(store.callees_of(symbol.id, None)?.len() as u32)
    } else {
        None
    };

    let partial_count = symbols
        .iter()
        .filter(|s| {
            s.decorators
                .as_deref()
                .map(|d| d.contains(",partial,"))
                .unwrap_or(false)
        })
        .count();
    let collapse_note = if partial_count > 1 {
        Some(format!(
            "{partial_count} partial-class declarations — listed separately here; \
             query search groups compatible declarations unless --no-collapse-partials is set"
        ))
    } else {
        None
    };

    let matched = symbols
        .iter()
        .map(|s| ExplainSymbol {
            id: s.id,
            name: s.name.clone(),
            kind: s.kind.clone(),
            file: s.file_path.clone(),
            line: s.line_start,
            language: crate::indexer::guess_language_for(&s.file_path).unwrap_or("unknown"),
        })
        .collect();

    let limitations = precision
        .iter()
        .flat_map(|precision| &precision.limitations)
        .map(|l| l.to_string())
        .collect();
    let mut precision_notes = edge_query_precision_notes("calls");
    precision_notes.extend(
        [
            "caller_count_counts_distinct_source_symbols_not_call_sites",
            "caller_count_is_name_or_type_based_not_definition_specific",
            "caller_language_filter_applies_to_source_symbols",
            "callee_count_counts_distinct_target_name_and_line_pairs",
            "edge_precision_describes_unique_definition_outgoing_edges_only",
        ]
        .into_iter()
        .map(String::from),
    );

    Ok(ExplainResponse {
        schema_version: 2,
        query: name.to_string(),
        language: language.map(String::from),
        edge_kind: "calls",
        match_status,
        matched,
        caller_count,
        caller_count_scope: "name_or_type_candidates",
        callee_count,
        edge_precision: precision,
        collapse_note,
        limitations,
        precision_notes,
    })
}

/// Uses the same bounded walk as `change_impact` for one seed. Each depth
/// keeps distinct hits, so cycles can revisit a symbol at a later depth.
/// The result reports the shortest distance and the total before the row cap.
pub fn impact(
    store: &Store,
    name: &str,
    max_depth: u32,
    language: Option<&str>,
) -> rusqlite::Result<ImpactResponse> {
    impact_with_row_limit(store, name, max_depth, language, IMPACT_ROW_LIMIT)
}

fn impact_with_row_limit(
    store: &Store,
    name: &str,
    max_depth: u32,
    language: Option<&str>,
    row_limit: usize,
) -> rusqlite::Result<ImpactResponse> {
    let depth = max_depth.clamp(1, 10);
    let (total, rows) =
        store.impact_of_many_bounded(&[name.to_string()], depth, row_limit, language)?;
    let impact: Vec<ImpactEntry> = rows
        .into_iter()
        .map(|row| ImpactEntry {
            symbol: symbol_hit_with_precision(row.symbol),
            depth: row.depth,
        })
        .collect();
    let count = u32::try_from(impact.len()).unwrap_or(u32::MAX);
    Ok(ImpactResponse {
        target: name.to_string(),
        max_depth: depth,
        language: language.map(String::from),
        total,
        count,
        name_collision: store.definition_count_filtered(name, language)?,
        truncated: count < total,
        row_limit: u32::try_from(row_limit).unwrap_or(u32::MAX),
        impact,
        precision_notes: impact_precision_notes(),
    })
}

pub fn files(
    store: &Store,
    prefix: Option<&str>,
    language: Option<&str>,
    row_limit: Option<u32>,
) -> rusqlite::Result<FilesResponse> {
    let row_limit_usize = row_limit.map(|limit| usize::try_from(limit).unwrap_or(usize::MAX));
    let (total, files) = match row_limit_usize {
        Some(limit) => store.files_under_bounded(prefix, language, limit)?,
        None => {
            let files = store.files_under(prefix, language)?;
            (files.len() as u32, files)
        }
    };
    let count = files.len() as u32;
    Ok(FilesResponse {
        total,
        prefix: prefix.map(String::from),
        language: language.map(String::from),
        count,
        truncated: count < total,
        row_limit,
        files,
    })
}

/// Parse a duration like "30s" / "10m" / "2h" / "1d" into seconds.
/// Errors on missing suffix, unknown suffix, a non-numeric prefix, or a value
/// that cannot be represented safely as an `i64` millisecond timestamp delta.
pub fn parse_duration(s: &str) -> Result<u64, String> {
    let Some((suffix_index, suffix)) = s.char_indices().next_back() else {
        return Err(format!("duration too short: {s:?}"));
    };
    if suffix_index == 0 {
        return Err(format!("duration too short: {s:?}"));
    }
    let num_part = &s[..suffix_index];
    let n: u64 = num_part
        .parse()
        .map_err(|_| format!("duration prefix not a non-negative integer: {num_part:?}"))?;
    let multiplier: u64 = match suffix {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        other => {
            return Err(format!(
                "unknown duration suffix {other:?}; expected s/m/h/d"
            ))
        }
    };
    let seconds = n
        .checked_mul(multiplier)
        .ok_or_else(|| format!("duration too large: {s:?}"))?;
    if seconds > (i64::MAX as u64) / 1000 {
        return Err(format!("duration too large: {s:?}"));
    }
    Ok(seconds)
}

#[derive(Debug, Serialize)]
pub struct RecentChangesResponse {
    pub since: String,
    pub window_secs: u64,
    pub window_start_unix_ms: i64,
    pub as_of_unix_ms: i64,
    pub timestamp_basis: &'static str,
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub files: Vec<FileEntry>,
    pub precision_notes: Vec<&'static str>,
}

pub const RECENT_CHANGES_DEFAULT_TOP: u32 = 200;
pub const RECENT_CHANGES_MAX_TOP: u32 = 500;

/// Indexed file snapshots whose stored source mtime falls within the last
/// `since` window (e.g. "2h"). This is a filesystem recency signal, not Git
/// history or indexing-time evidence.
///
/// The legacy `indexed_at` column stores source metadata mtime in milliseconds,
/// so both interval bounds use that unit.
pub fn recent_changes(store: &Store, since: &str) -> Result<RecentChangesResponse, String> {
    recent_changes_with_limit(store, since, None)
}

pub fn recent_changes_bounded(
    store: &Store,
    since: &str,
    top: u32,
) -> Result<RecentChangesResponse, String> {
    recent_changes_with_limit(store, since, Some(top.max(1)))
}

fn recent_changes_with_limit(
    store: &Store,
    since: &str,
    row_limit: Option<u32>,
) -> Result<RecentChangesResponse, String> {
    let window_secs = parse_duration(since)?;
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_millis(),
    )
    .map_err(|_| "current time exceeds the supported millisecond range".to_string())?;
    let window_ms = i64::try_from(window_secs)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1000))
        .ok_or_else(|| format!("duration too large: {since:?}"))?;
    let threshold_ms = now_ms
        .checked_sub(window_ms)
        .ok_or_else(|| format!("duration too large: {since:?}"))?;
    let (total, files) = match row_limit {
        Some(limit) => store
            .files_with_mtime_between_bounded(
                threshold_ms,
                now_ms,
                usize::try_from(limit).unwrap_or(usize::MAX),
            )
            .map_err(|error| error.to_string())?,
        None => {
            let files = store
                .files_with_mtime_between(threshold_ms, now_ms)
                .map_err(|error| error.to_string())?;
            let total = u32::try_from(files.len()).unwrap_or(u32::MAX);
            (total, files)
        }
    };
    let count = u32::try_from(files.len()).unwrap_or(u32::MAX);
    Ok(RecentChangesResponse {
        since: since.to_string(),
        window_secs,
        window_start_unix_ms: threshold_ms,
        as_of_unix_ms: now_ms,
        timestamp_basis: "stored_source_mtime",
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        files,
        precision_notes: vec![
            "indexed_at_is_stored_source_mtime_not_indexing_time",
            "source_mtime_is_not_git_history_or_proof_of_content_change",
            "stale_index_may_omit_unindexed_worktree_changes",
            "future_source_mtimes_are_excluded",
        ],
    })
}

#[derive(Debug, Serialize)]
pub struct UnreferencedResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Number of candidates matching the filters before the MCP row cap.
    pub total: u32,
    /// Number of candidates included in this response.
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub symbols: Vec<SymbolHit>,
    pub precision_notes: Vec<String>,
}

pub const UNREFERENCED_DEFAULT_TOP: u32 = 100;
pub const UNREFERENCED_MAX_TOP: u32 = 500;

/// Symbols with no indexed reference candidates, not proven dead code.
pub fn unreferenced(
    store: &Store,
    kind: Option<&str>,
    language: Option<&str>,
    row_limit: Option<u32>,
) -> rusqlite::Result<UnreferencedResponse> {
    let (total, symbols) = match row_limit {
        Some(limit) => store.unreferenced_bounded(
            kind,
            language,
            "",
            "root",
            false,
            usize::try_from(limit).unwrap_or(usize::MAX),
        )?,
        None => {
            let symbols = store.unreferenced(kind, language)?;
            let total = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
            (total, symbols)
        }
    };
    let syms: Vec<SymbolHit> = symbols.into_iter().map(symbol_hit_with_precision).collect();
    let count = u32::try_from(syms.len()).unwrap_or(u32::MAX);
    Ok(UnreferencedResponse {
        kind: kind.map(String::from),
        language: language.map(String::from),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        symbols: syms,
        precision_notes: unreferenced_precision_notes(),
    })
}

#[derive(Debug, Serialize)]
pub struct ApiSurfaceResponse {
    pub prefix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Number of symbols matching the filters before the MCP row cap.
    pub total: u32,
    /// Number of symbols included in this response.
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub symbols: Vec<SymbolHit>,
    pub precision_notes: Vec<String>,
}

pub const API_SURFACE_DEFAULT_TOP: u32 = 100;
pub const API_SURFACE_MAX_TOP: u32 = 500;

/// Symbols under `prefix` that are referenced from outside `prefix`.
pub fn api_surface(
    store: &Store,
    prefix: &str,
    language: Option<&str>,
    row_limit: Option<u32>,
) -> rusqlite::Result<ApiSurfaceResponse> {
    let (total, symbols) = match row_limit {
        Some(limit) => store.api_surface_bounded(
            prefix,
            language,
            usize::try_from(limit).unwrap_or(usize::MAX),
        )?,
        None => {
            let symbols = store.api_surface(prefix, language)?;
            let total = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
            (total, symbols)
        }
    };
    let syms: Vec<SymbolHit> = symbols.into_iter().map(symbol_hit_with_precision).collect();
    let count = u32::try_from(syms.len()).unwrap_or(u32::MAX);
    let mut precision_notes = graph_precision_notes();
    precision_notes
        .push("external_surface_is_name_and_kind_matched_not_definition_resolved".to_string());
    precision_notes
        .push("same_named_definitions_can_be_false_positive_surface_candidates".to_string());
    Ok(ApiSurfaceResponse {
        prefix: prefix.to_string(),
        language: language.map(String::from),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        symbols: syms,
        precision_notes,
    })
}

pub(crate) fn database_path_identity(store: &Store) -> Option<String> {
    store.db_path().to_str().map(str::to_owned)
}

#[derive(Debug, Serialize)]
pub struct ImportEntry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub line: u32,
}

#[derive(Debug, Serialize)]
pub struct ImportsResponse {
    pub file: String,
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub imports: Vec<ImportEntry>,
    pub precision_notes: Vec<String>,
}

pub const IMPORTS_DEFAULT_TOP: u32 = 200;
pub const IMPORTS_MAX_TOP: u32 = 500;

#[derive(Debug, Serialize)]
pub struct ImportedByResponse {
    /// Backward-compatible alias for `query`.
    pub name: String,
    pub query: String,
    pub match_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub files: Vec<String>,
    pub precision_notes: Vec<String>,
}

pub const IMPORTED_BY_DEFAULT_TOP: u32 = 200;
pub const IMPORTED_BY_MAX_TOP: u32 = 500;

pub fn imports(
    store: &Store,
    file: &str,
    row_limit: Option<u32>,
) -> rusqlite::Result<ImportsResponse> {
    let (total, triples) = match row_limit {
        Some(limit) => {
            store.imports_of_bounded(file, usize::try_from(limit).unwrap_or(usize::MAX))?
        }
        None => {
            let triples = store.imports_of(file)?;
            let total = u32::try_from(triples.len()).unwrap_or(u32::MAX);
            (total, triples)
        }
    };
    let imports: Vec<ImportEntry> = triples
        .into_iter()
        .map(|(name, path, line)| ImportEntry { name, path, line })
        .collect();
    let count = u32::try_from(imports.len()).unwrap_or(u32::MAX);
    Ok(ImportsResponse {
        file: file.to_string(),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        imports,
        precision_notes: vec![
            "indexed_static_import_declarations_only".to_string(),
            "dynamic_imports_and_runtime_loading_may_be_missing".to_string(),
        ],
    })
}

/// Symbols syntactically extracted from one indexed file.
#[derive(Debug, Serialize)]
pub struct SymbolsInFileResponse {
    pub file: String,
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    pub symbols: Vec<SymbolHit>,
    pub precision_notes: Vec<String>,
}

pub const SYMBOLS_IN_FILE_DEFAULT_TOP: u32 = 200;
pub const SYMBOLS_IN_FILE_MAX_TOP: u32 = 500;

pub fn symbols_in_file(
    store: &Store,
    file: &str,
    row_limit: Option<u32>,
) -> rusqlite::Result<SymbolsInFileResponse> {
    let (total, symbols) = match row_limit {
        Some(limit) => {
            store.symbols_in_file_bounded(file, usize::try_from(limit).unwrap_or(usize::MAX))?
        }
        None => {
            let symbols = store.symbols_in_file(file)?;
            let total = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
            (total, symbols)
        }
    };
    let syms: Vec<SymbolHit> = symbols.into_iter().map(SymbolHit::from).collect();
    let count = u32::try_from(syms.len()).unwrap_or(u32::MAX);
    Ok(SymbolsInFileResponse {
        file: file.to_string(),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        symbols: syms,
        precision_notes: vec![
            "symbols_are_syntactically_extracted_not_compiler_resolved".to_string(),
            "generated_or_dynamic_declarations_may_be_missing".to_string(),
        ],
    })
}

#[derive(Debug, Serialize)]
pub struct OutlineNode {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub line_start: u32,
    pub line_end: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<OutlineNode>,
}

#[derive(Debug, Serialize)]
pub struct OutlineResponse {
    pub file: String,
    pub total: u32,
    pub count: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tree_depth_limit: Option<u32>,
    pub depth_limited: bool,
    pub nodes: Vec<OutlineNode>,
    pub precision_notes: Vec<String>,
}

pub const OUTLINE_DEFAULT_TOP: u32 = 200;
pub const OUTLINE_MAX_TOP: u32 = 500;
pub const OUTLINE_MAX_DEPTH: u32 = 64;

/// Build a tree of a file's symbols via `parent_id` chains. Returns top-level
/// nodes (parent_id IS NULL); each node holds its children sorted by line.
/// The CLI path materializes the complete file before in-memory tree construction.
pub fn outline(store: &Store, file: &str) -> rusqlite::Result<OutlineResponse> {
    let flat = store.symbols_in_file(file)?;
    let total = u32::try_from(flat.len()).unwrap_or(u32::MAX);
    Ok(build_outline_response(file, total, flat, None, None, false))
}

pub fn outline_bounded(store: &Store, file: &str, top: u32) -> rusqlite::Result<OutlineResponse> {
    let top = top.max(1);
    let (total, flat, depth_limited) = store.outline_symbols_bounded(
        file,
        usize::try_from(top).unwrap_or(usize::MAX),
        OUTLINE_MAX_DEPTH,
    )?;
    Ok(build_outline_response(
        file,
        total,
        flat,
        Some(top),
        Some(OUTLINE_MAX_DEPTH),
        depth_limited,
    ))
}

fn build_outline_response(
    file: &str,
    total: u32,
    flat: Vec<Symbol>,
    row_limit: Option<u32>,
    tree_depth_limit: Option<u32>,
    depth_limited: bool,
) -> OutlineResponse {
    let fetched = u32::try_from(flat.len()).unwrap_or(u32::MAX);

    // Child lists keyed by parent id (None = root).
    let mut children_of: HashMap<Option<i64>, Vec<Symbol>> = HashMap::new();
    for sym in flat {
        children_of.entry(sym.parent_id).or_default().push(sym);
    }

    fn build(
        parent_id: Option<i64>,
        children_of: &mut HashMap<Option<i64>, Vec<Symbol>>,
        count: &mut u32,
    ) -> Vec<OutlineNode> {
        let mut nodes = children_of.remove(&parent_id).unwrap_or_default();
        nodes.sort_by(|left, right| {
            left.line_start
                .cmp(&right.line_start)
                .then(left.id.cmp(&right.id))
        });
        nodes
            .into_iter()
            .map(|symbol| {
                *count = count.saturating_add(1);
                OutlineNode {
                    id: symbol.id,
                    name: symbol.name,
                    kind: symbol.kind,
                    line_start: symbol.line_start,
                    line_end: symbol.line_end,
                    signature: symbol.signature,
                    children: build(Some(symbol.id), children_of, count),
                }
            })
            .collect()
    }

    let mut count = 0;
    let nodes = build(None, &mut children_of, &mut count);
    let hierarchy_incomplete = count < fetched
        || (count < total && row_limit.is_some_and(|limit| count < limit) && !depth_limited);
    let truncated = count < total;
    let truncation_reason = if depth_limited {
        Some("depth_limit")
    } else if hierarchy_incomplete {
        Some("hierarchy_incomplete")
    } else if truncated {
        Some("top")
    } else {
        None
    };
    let mut precision_notes = vec![
        "tree_uses_syntactically_extracted_parent_relationships".to_string(),
        "generated_or_dynamic_declarations_may_be_missing".to_string(),
    ];
    if depth_limited {
        precision_notes.push("descendants_beyond_tree_depth_limit_are_omitted".to_string());
    }
    if hierarchy_incomplete {
        precision_notes.push("some_indexed_parent_chains_could_not_be_attached".to_string());
    }
    OutlineResponse {
        file: file.to_string(),
        total,
        count,
        truncated,
        truncation_reason,
        row_limit,
        tree_depth_limit,
        depth_limited,
        nodes,
        precision_notes,
    }
}

/// `match_kind`: "name" (default) matches the leaf binding;
/// "path" matches the fully-qualified import path exactly.
/// `language` scopes to a single language (defends against monorepo name collisions).
pub fn imported_by(
    store: &Store,
    query: &str,
    match_kind: &str,
    language: Option<&str>,
    row_limit: Option<u32>,
) -> rusqlite::Result<ImportedByResponse> {
    let effective_match_kind = if match_kind == "path" { "path" } else { "name" };
    let limit = row_limit.map(|value| usize::try_from(value).unwrap_or(usize::MAX));
    let (total, files) = match (effective_match_kind, limit) {
        ("path", Some(limit)) => store.imported_by_path_bounded(query, language, limit)?,
        ("path", None) => {
            let files = store.imported_by_path(query, language)?;
            (u32::try_from(files.len()).unwrap_or(u32::MAX), files)
        }
        (_, Some(limit)) => store.imported_by_name_bounded(query, language, limit)?,
        (_, None) => {
            let files = store.imported_by_name(query, language)?;
            (u32::try_from(files.len()).unwrap_or(u32::MAX), files)
        }
    };
    let count = u32::try_from(files.len()).unwrap_or(u32::MAX);
    let mut precision_notes = vec![
        "matches_indexed_static_import_declarations_only".to_string(),
        "dynamic_or_cross_language_dependencies_may_be_missing".to_string(),
    ];
    precision_notes.push(match effective_match_kind {
        "path" => "path_matching_requires_a_recorded_fully_qualified_import_path".to_string(),
        _ => "leaf_name_matching_can_pool_unrelated_import_paths".to_string(),
    });
    Ok(ImportedByResponse {
        name: query.to_string(),
        query: query.to_string(),
        match_kind: effective_match_kind.to_string(),
        language: language.map(String::from),
        total,
        count,
        truncated: row_limit.is_some() && total > count,
        row_limit,
        files,
        precision_notes,
    })
}

/// Outcome of comparing a file's current structural shape against the
/// fingerprint stored in the index.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangeClass {
    /// No stored fingerprint — never indexed (or indexed pre-0.28 before the
    /// column existed, not yet re-indexed).
    FirstSeen,
    /// Fingerprint matches — only line numbers / whitespace / comments differ.
    Cosmetic,
    /// Fingerprint differs — signatures, edges, or imports changed.
    Structural,
}

/// Structured response for `mmcg_change_class`. Both fingerprints are surfaced
/// so consumers can sanity-check against `sqlite3` or persist across sessions.
#[derive(Debug, serde::Serialize)]
pub struct ChangeClassReport {
    pub file: String,
    pub class: ChangeClass,
    pub stored_fingerprint: Option<String>,
    pub current_fingerprint: String,
}

/// Classify a file's current state against its last-indexed fingerprint.
/// `rel_path` is relative to `root`. Errors if the file can't be parsed or no
/// extractor supports the extension.
pub fn classify_change(
    store: &crate::store::Store,
    root: &std::path::Path,
    rel_path: &str,
) -> Result<ChangeClassReport, String> {
    classify_change_using(store, root, rel_path, || {})
}

fn classify_change_using(
    store: &crate::store::Store,
    root: &std::path::Path,
    rel_path: &str,
    after_read: impl FnOnce(),
) -> Result<ChangeClassReport, String> {
    let data_version_before = store
        .data_version()
        .map_err(|error| format!("read index revision: {error}"))?;
    let read_snapshot = StoreReadSnapshot::begin(store)
        .map_err(|error| format!("begin index snapshot: {error}"))?;
    let stored = store
        .file_fingerprint(rel_path)
        .map_err(|error| format!("read fingerprint for {rel_path}: {error}"))?;
    let full_path = root.join(rel_path);
    let extractor = crate::indexer::extractor_for_path(&full_path)
        .ok_or_else(|| format!("no extractor for {rel_path}"))?;
    let pending = crate::indexer::parse_one(&full_path, root, extractor.as_ref())
        .map_err(|e| format!("parse {rel_path}: {e:?}"))?;
    let current = crate::fingerprint::compute_structural_fingerprint(&pending);
    after_read();
    read_snapshot
        .finish()
        .map_err(|_| "snapshot_changed".to_string())?;
    if store
        .data_version()
        .map_err(|_| "snapshot_changed".to_string())?
        != data_version_before
        || store.ensure_source_snapshot_current().is_err()
    {
        return Err("snapshot_changed".into());
    }
    let class = match stored.as_deref() {
        None => ChangeClass::FirstSeen,
        Some("") => ChangeClass::FirstSeen,
        Some(s) if s == current => ChangeClass::Cosmetic,
        Some(_) => ChangeClass::Structural,
    };
    Ok(ChangeClassReport {
        file: rel_path.to_string(),
        class,
        stored_fingerprint: stored,
        current_fingerprint: current,
    })
}

const MAP_PATH_LIMIT: usize = 50_000;
const MAP_LANGUAGE_LIMIT: usize = 20;
const MAP_COMPONENT_LIMIT: usize = 20;
const MAP_BOUNDARY_LIMIT: usize = 20;
const MAP_BOUNDARY_GLOBAL_LIMIT: usize = 400;
const MAP_ENTRY_LIMIT: usize = 50;
const MAP_CYCLE_EDGE_LIMIT: usize = 50_000;
const MAP_CYCLE_LIMIT: usize = 50;
const MAP_CYCLE_MEMBERSHIP_LIMIT: usize = 500;
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize)]
pub struct MapSection<T> {
    pub total: Option<u32>,
    pub returned: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
    pub items: Vec<T>,
}

#[derive(Debug, Serialize)]
pub struct MapCount {
    pub total: Option<u32>,
    pub returned: u32,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct MapScope {
    pub path: String,
    pub kind: String,
    pub depth: u8,
    pub aggregation_paths_truncated: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub production_only: bool,
}

#[derive(Debug, Serialize)]
pub struct MapLanguage {
    pub language: String,
    pub file_count: u32,
}

#[derive(Debug, Serialize)]
pub struct MapComponent {
    pub path: String,
    pub file_count: u32,
    pub languages: Vec<MapLanguage>,
    pub boundaries: MapSection<SymbolHit>,
}

#[derive(Debug, Serialize)]
pub struct MapEntryPoint {
    pub file: String,
    pub classification: &'static str,
    pub evidence: MapEvidence,
}

#[derive(Debug, Serialize)]
pub struct MapEvidence {
    pub kind: &'static str,
    pub matched: String,
}

#[derive(Debug, Serialize)]
pub struct MapNote {
    pub code: &'static str,
    pub message: &'static str,
}

#[derive(Debug, Serialize)]
pub struct MapHotspot {
    pub name: String,
    pub kind: String,
    pub file: String,
    pub line: u32,
    pub in_degree: u32,
    pub name_collision: u32,
    pub edge_precision: EdgePrecision,
}

#[derive(Debug, Serialize)]
pub struct MapLimits {
    pub paths: u32,
    pub languages: u32,
    pub components: u32,
    pub boundaries_per_component: u32,
    pub boundaries_global: u32,
    pub entry_points: u32,
    pub hotspots: u32,
    pub cycle_edges: u32,
    pub cycles: u32,
    pub cycle_memberships: u32,
}

#[derive(Debug, Serialize)]
pub struct ProjectMapResponse {
    pub schema_version: u32,
    pub scope: MapScope,
    pub files: MapCount,
    pub languages: MapSection<MapLanguage>,
    pub components: MapSection<MapComponent>,
    pub entry_points: MapSection<MapEntryPoint>,
    pub hotspots: MapSection<MapHotspot>,
    pub cycles: MapSection<Vec<String>>,
    pub limits: MapLimits,
    pub precision_notes: Vec<MapNote>,
}

impl ProjectMapResponse {
    pub fn is_partial(&self) -> bool {
        self.scope.aggregation_paths_truncated
            || self.files.truncated
            || self.languages.truncated
            || self.components.truncated
            || self.entry_points.truncated
            || self.hotspots.truncated
            || self.cycles.truncated
            || self
                .components
                .items
                .iter()
                .any(|component| component.boundaries.truncated)
    }

    pub fn truncation_reasons(&self) -> Vec<&'static str> {
        fn record(
            reasons: &mut BTreeSet<&'static str>,
            truncated: bool,
            reason: Option<&'static str>,
        ) {
            if truncated {
                reasons.insert(reason.unwrap_or("unspecified_truncation"));
            }
        }

        let mut reasons = BTreeSet::new();
        if self.scope.aggregation_paths_truncated {
            reasons.insert("path_work_limit");
        }
        record(
            &mut reasons,
            self.files.truncated,
            self.files.truncation_reason,
        );
        record(
            &mut reasons,
            self.languages.truncated,
            self.languages.truncation_reason,
        );
        record(
            &mut reasons,
            self.components.truncated,
            self.components.truncation_reason,
        );
        record(
            &mut reasons,
            self.entry_points.truncated,
            self.entry_points.truncation_reason,
        );
        record(
            &mut reasons,
            self.hotspots.truncated,
            self.hotspots.truncation_reason,
        );
        record(
            &mut reasons,
            self.cycles.truncated,
            self.cycles.truncation_reason,
        );
        for component in &self.components.items {
            record(
                &mut reasons,
                component.boundaries.truncated,
                component.boundaries.truncation_reason,
            );
        }
        reasons.into_iter().collect()
    }
}

pub fn normalize_map_path(input: &str) -> Result<String, String> {
    let replaced = input.replace('\\', "/");
    if replaced.starts_with('/')
        || replaced.starts_with("//")
        || replaced.as_bytes().get(1) == Some(&b':')
    {
        return Err("map path must be repository-relative".into());
    }
    let mut parts = Vec::new();
    for part in replaced.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err("map path cannot contain parent traversal".into());
        }
        if part.chars().any(|ch| ch == '\0' || ch.is_control()) {
            return Err("map path cannot contain control characters".into());
        }
        parts.push(part);
    }
    Ok(parts.join("/"))
}

fn map_language(path: &str) -> String {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    lang_from_ext(ext).to_string()
}

pub(crate) fn component_for_file(scope: &str, kind: &str, file: &str, depth: u8) -> String {
    if kind == "file" {
        return file.to_string();
    }
    let prefix = if scope.is_empty() {
        String::new()
    } else {
        format!("{scope}/")
    };
    let relative = file.strip_prefix(&prefix).unwrap_or(file);
    let parent = std::path::Path::new(relative)
        .parent()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    if parent.is_empty() {
        return ".".into();
    }
    let local = parent
        .split('/')
        .take(depth as usize)
        .collect::<Vec<_>>()
        .join("/");
    local
}

fn language_items(counts: std::collections::BTreeMap<String, u32>) -> Vec<MapLanguage> {
    let mut items = counts
        .into_iter()
        .map(|(language, file_count)| MapLanguage {
            language,
            file_count,
        })
        .collect::<Vec<_>>();
    items.sort_by(|a, b| {
        b.file_count
            .cmp(&a.file_count)
            .then_with(|| a.language.cmp(&b.language))
    });
    items
}

fn boundary_scope(scope: &str, kind: &str, component: &str) -> Option<MapBoundaryScope> {
    if kind == "file" {
        None
    } else if component == "." {
        Some(MapBoundaryScope {
            label: component.to_string(),
            path: scope.to_string(),
            match_mode: MapBoundaryMatch::Direct,
        })
    } else {
        Some(MapBoundaryScope {
            label: component.to_string(),
            path: if scope.is_empty() {
                component.to_string()
            } else {
                format!("{scope}/{component}")
            },
            match_mode: MapBoundaryMatch::Recursive,
        })
    }
}

pub(crate) fn map_cycle_components(edges: &[(String, String)]) -> Vec<Vec<String>> {
    let mut graph: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut reverse: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (from, to) in edges {
        graph.entry(from.clone()).or_default().push(to.clone());
        graph.entry(to.clone()).or_default();
        reverse.entry(to.clone()).or_default().push(from.clone());
        reverse.entry(from.clone()).or_default();
    }
    for neighbors in graph.values_mut().chain(reverse.values_mut()) {
        neighbors.sort();
        neighbors.dedup();
    }

    let mut visited = std::collections::BTreeSet::new();
    let mut order = Vec::new();
    for start in graph.keys() {
        if !visited.insert(start.clone()) {
            continue;
        }
        let mut stack = vec![(start.clone(), false)];
        while let Some((node, expanded)) = stack.pop() {
            if expanded {
                order.push(node);
                continue;
            }
            stack.push((node.clone(), true));
            if let Some(neighbors) = graph.get(&node) {
                for neighbor in neighbors.iter().rev() {
                    if visited.insert(neighbor.clone()) {
                        stack.push((neighbor.clone(), false));
                    }
                }
            }
        }
    }

    visited.clear();
    let mut components = Vec::new();
    for start in order.into_iter().rev() {
        if !visited.insert(start.clone()) {
            continue;
        }
        let mut component = Vec::new();
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            component.push(node.clone());
            if let Some(neighbors) = reverse.get(&node) {
                for neighbor in neighbors.iter().rev() {
                    if visited.insert(neighbor.clone()) {
                        stack.push(neighbor.clone());
                    }
                }
            }
        }
        if component.len() >= 2 {
            component.sort();
            components.push(component);
        }
    }
    components.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    components
}

/// Empty head-side projection for consumers that still need to explain a
/// fully deleted scope. The ordinary `map` command keeps its explicit
/// no-files error; Lens uses this only when Git impact proves the deletion.
pub(crate) fn empty_project_map(
    path: &str,
    depth: u8,
    production_only: bool,
) -> Result<ProjectMapResponse, String> {
    let normalized = normalize_map_path(path)?;
    Ok(ProjectMapResponse {
        schema_version: 1,
        scope: MapScope {
            path: if normalized.is_empty() {
                ".".into()
            } else {
                normalized
            },
            kind: if path.is_empty() || path == "." {
                "root".into()
            } else {
                "directory".into()
            },
            depth: depth.clamp(1, 6),
            aggregation_paths_truncated: false,
            production_only,
        },
        files: MapCount {
            total: Some(0),
            returned: 0,
            truncated: false,
            truncation_reason: None,
        },
        languages: empty_map_section(),
        components: empty_map_section(),
        entry_points: empty_map_section(),
        hotspots: empty_map_section(),
        cycles: empty_map_section(),
        limits: MapLimits {
            paths: MAP_PATH_LIMIT as u32,
            languages: MAP_LANGUAGE_LIMIT as u32,
            components: MAP_COMPONENT_LIMIT as u32,
            boundaries_per_component: MAP_BOUNDARY_LIMIT as u32,
            boundaries_global: MAP_BOUNDARY_GLOBAL_LIMIT as u32,
            entry_points: MAP_ENTRY_LIMIT as u32,
            hotspots: 100,
            cycle_edges: MAP_CYCLE_EDGE_LIMIT as u32,
            cycles: MAP_CYCLE_LIMIT as u32,
            cycle_memberships: MAP_CYCLE_MEMBERSHIP_LIMIT as u32,
        },
        precision_notes: Vec::new(),
    })
}

fn empty_map_section<T>() -> MapSection<T> {
    MapSection {
        total: Some(0),
        returned: 0,
        truncated: false,
        truncation_reason: None,
        items: Vec::new(),
    }
}

pub fn project_map_with_options(
    store: &Store,
    path: &str,
    depth: u8,
    top: u32,
    production_only: bool,
) -> Result<ProjectMapResponse, String> {
    let depth = depth.clamp(1, 6);
    let top = top.clamp(1, 100);
    let normalized = normalize_map_path(path)?;
    let kind = if normalized.is_empty() {
        "root"
    } else if store
        .file_mtime(&normalized)
        .map_err(|error| error.to_string())?
        .is_some()
    {
        "file"
    } else {
        "directory"
    };
    let mut selected = store
        .map_paths_filtered(&normalized, kind, MAP_PATH_LIMIT + 1, production_only)
        .map_err(|error| error.to_string())?;
    if selected.is_empty() {
        return Err(if production_only {
            "map production scope has no indexed files"
        } else {
            "map scope has no indexed files"
        }
        .into());
    }
    let paths_truncated = selected.len() > MAP_PATH_LIMIT;
    selected.truncate(MAP_PATH_LIMIT);
    let mut language_counts = std::collections::BTreeMap::new();
    let mut component_counts: std::collections::BTreeMap<
        String,
        (u32, std::collections::BTreeMap<String, u32>),
    > = std::collections::BTreeMap::new();
    for file in &selected {
        let language = map_language(file);
        *language_counts.entry(language.clone()).or_insert(0) += 1;
        let component = component_for_file(&normalized, kind, file, depth);
        let entry = component_counts.entry(component).or_default();
        entry.0 += 1;
        *entry.1.entry(language).or_insert(0) += 1;
    }
    let language_total = language_counts.len();
    let mut languages = language_items(language_counts);
    languages.truncate(MAP_LANGUAGE_LIMIT);
    let languages_truncated = paths_truncated || language_total > languages.len();
    let language_truncation_reason = if paths_truncated {
        Some("path_work_limit")
    } else if language_total > languages.len() {
        Some("language_limit")
    } else {
        None
    };

    let mut components_raw = component_counts.into_iter().collect::<Vec<_>>();
    components_raw.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
    let component_total = components_raw.len();
    components_raw.truncate((top as usize).min(MAP_COMPONENT_LIMIT));
    let boundary_scopes = components_raw
        .iter()
        .filter_map(|(component, _)| boundary_scope(&normalized, kind, component))
        .collect::<Vec<_>>();
    let boundary_rows = store
        .map_boundaries_filtered(
            &boundary_scopes,
            MAP_BOUNDARY_LIMIT + 1,
            MAP_BOUNDARY_GLOBAL_LIMIT + 1,
            production_only,
        )
        .map_err(|error| error.to_string())?;
    let boundary_global_probe = (boundary_rows.len() > MAP_BOUNDARY_GLOBAL_LIMIT)
        .then(|| boundary_rows[MAP_BOUNDARY_GLOBAL_LIMIT].component.clone());
    let mut boundaries_by_component: std::collections::BTreeMap<String, Vec<SymbolHit>> =
        Default::default();
    for row in boundary_rows.into_iter().take(MAP_BOUNDARY_GLOBAL_LIMIT) {
        boundaries_by_component
            .entry(row.component)
            .or_default()
            .push(SymbolHit::from(row.symbol));
    }
    let mut components = Vec::with_capacity(components_raw.len());
    for (component_path, (file_count, counts)) in components_raw {
        let mut boundary_items = boundaries_by_component
            .remove(&component_path)
            .unwrap_or_default();
        let boundary_global_may_have_cut = boundary_global_probe
            .as_ref()
            .is_some_and(|first_uncertain| &component_path >= first_uncertain);
        let boundary_cap_exceeded = boundary_items.len() > MAP_BOUNDARY_LIMIT;
        let (boundary_truncated, boundary_reason) = if paths_truncated {
            (true, Some("path_work_limit"))
        } else if boundary_global_may_have_cut {
            (true, Some("global_probe_limit"))
        } else if boundary_cap_exceeded {
            (true, Some("top_probe"))
        } else {
            (false, None)
        };
        boundary_items.truncate(MAP_BOUNDARY_LIMIT);
        components.push(MapComponent {
            path: component_path,
            file_count,
            languages: language_items(counts),
            boundaries: MapSection {
                total: if boundary_truncated {
                    None
                } else {
                    Some(boundary_items.len() as u32)
                },
                returned: boundary_items.len() as u32,
                truncated: boundary_truncated,
                truncation_reason: boundary_reason,
                items: boundary_items,
            },
        });
    }

    const ENTRY_NAMES: &[(&str, u8)] = &[
        ("main.rs", 1),
        ("main.go", 1),
        ("main.py", 1),
        ("__main__.py", 1),
        ("Program.cs", 2),
        ("Main.java", 2),
        ("index.php", 2),
        ("app.py", 3),
        ("index.ts", 3),
        ("index.tsx", 3),
        ("index.js", 3),
        ("index.jsx", 3),
        ("lib.rs", 4),
        ("mod.rs", 4),
    ];
    let mut entry_points = Vec::new();
    for file in &selected {
        let basename = std::path::Path::new(file)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("");
        if let Some((_, priority)) = ENTRY_NAMES.iter().find(|(name, _)| *name == basename) {
            entry_points.push((
                *priority,
                MapEntryPoint {
                    file: file.clone(),
                    classification: "heuristic",
                    evidence: MapEvidence {
                        kind: "filename",
                        matched: basename.to_string(),
                    },
                },
            ));
        }
    }
    entry_points.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.file.cmp(&b.1.file)));
    let entry_total = entry_points.len();
    let entry_points = entry_points
        .into_iter()
        .take(MAP_ENTRY_LIMIT)
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();
    let entry_points_truncated = paths_truncated || entry_total > entry_points.len();
    let entry_point_truncation_reason = if paths_truncated {
        Some("path_work_limit")
    } else if entry_total > entry_points.len() {
        Some("entry_point_limit")
    } else {
        None
    };

    let hotspot_probe = top as usize + 1;
    let hotspot_rows = store
        .map_centrality_filtered(&normalized, kind, hotspot_probe, production_only)
        .map_err(|error| error.to_string())?;
    let mut hotspot_items = hotspot_rows
        .into_iter()
        .map(|row| MapHotspot {
            name: row.symbol.name,
            kind: row.symbol.kind,
            file: row.symbol.file_path.clone(),
            line: row.symbol.line_start,
            in_degree: row.in_degree,
            name_collision: row.name_collision,
            edge_precision: lang_precision(&row.symbol.file_path),
        })
        .collect::<Vec<_>>();
    let hotspots_truncated = hotspot_items.len() > top as usize;
    if hotspots_truncated {
        hotspot_items.truncate(top as usize);
    }

    let (import_edges, cycle_work_truncated) = store
        .map_import_edges_capped_filtered(&normalized, kind, MAP_CYCLE_EDGE_LIMIT, production_only)
        .map_err(|error| error.to_string())?;
    let (cycle_total, cycle_items, cycle_output_reason) = if cycle_work_truncated {
        (None, Vec::new(), None)
    } else {
        let all_cycles = map_cycle_components(&import_edges);
        let total = all_cycles.len();
        let mut memberships = 0usize;
        let mut retained = Vec::new();
        let mut cycle_limit_reached = false;
        let mut membership_limit_reached = false;
        for cycle in all_cycles {
            if retained.len() >= MAP_CYCLE_LIMIT {
                cycle_limit_reached = true;
                break;
            }
            if memberships + cycle.len() <= MAP_CYCLE_MEMBERSHIP_LIMIT {
                memberships += cycle.len();
                retained.push(cycle);
            } else {
                membership_limit_reached = true;
            }
        }
        let reason = match (cycle_limit_reached, membership_limit_reached) {
            (true, true) => Some("cycle_and_membership_limit"),
            (true, false) => Some("cycle_limit"),
            (false, true) => Some("cycle_membership_limit"),
            (false, false) => None,
        };
        (Some(total as u32), retained, reason)
    };

    let mut precision_notes = vec![
        MapNote {
            code: "syntactic_graph",
            message: "Call and import edges are syntactic candidates and may miss dynamic dispatch, generated code, or reflection.",
        },
        MapNote {
            code: "heuristic_entry_points",
            message: "Entry points are filename heuristics, not runtime reachability claims.",
        },
        MapNote {
            code: "name_resolution",
            message: "Targets are name-based candidates without compiler type resolution; boundaries, cycles, and hotspots may over-approximate collisions.",
        },
    ];
    if paths_truncated {
        precision_notes.push(MapNote {
            code: "path_work_limit",
            message: "Language and component counts are based on the first 50000 indexed paths in lexical order.",
        });
    }
    if hotspot_items.iter().any(|item| item.name_collision > 1) {
        precision_notes.push(MapNote {
            code: "name_collision",
            message: "One or more hotspots pool callers across same-named definitions.",
        });
    }
    if cycle_work_truncated {
        precision_notes.push(MapNote {
            code: "work_limit",
            message:
                "Cycle analysis was skipped because the scoped import graph exceeded 50000 edges.",
        });
    }

    Ok(ProjectMapResponse {
        schema_version: 1,
        scope: MapScope {
            path: if normalized.is_empty() {
                ".".into()
            } else {
                normalized
            },
            kind: kind.into(),
            depth,
            aggregation_paths_truncated: paths_truncated,
            production_only,
        },
        files: MapCount {
            total: (!paths_truncated).then_some(selected.len() as u32),
            returned: selected.len() as u32,
            truncated: paths_truncated,
            truncation_reason: paths_truncated.then_some("path_work_limit"),
        },
        languages: MapSection {
            total: (!paths_truncated).then_some(language_total as u32),
            returned: languages.len() as u32,
            truncated: languages_truncated,
            truncation_reason: language_truncation_reason,
            items: languages,
        },
        components: MapSection {
            total: (!paths_truncated).then_some(component_total as u32),
            returned: components.len() as u32,
            truncated: paths_truncated || component_total > components.len(),
            truncation_reason: if paths_truncated {
                Some("path_work_limit")
            } else if component_total > components.len() {
                Some("top_limit")
            } else {
                None
            },
            items: components,
        },
        entry_points: MapSection {
            total: (!paths_truncated).then_some(entry_total as u32),
            returned: entry_points.len() as u32,
            truncated: entry_points_truncated,
            truncation_reason: entry_point_truncation_reason,
            items: entry_points,
        },
        hotspots: MapSection {
            total: if hotspots_truncated {
                None
            } else {
                Some(hotspot_items.len() as u32)
            },
            returned: hotspot_items.len() as u32,
            truncated: hotspots_truncated,
            truncation_reason: hotspots_truncated.then_some("top_probe"),
            items: hotspot_items,
        },
        cycles: MapSection {
            total: cycle_total,
            returned: cycle_items.len() as u32,
            truncated: cycle_work_truncated
                || cycle_total.is_some_and(|total| total > cycle_items.len() as u32),
            truncation_reason: if cycle_work_truncated {
                Some("work_limit")
            } else {
                cycle_output_reason
            },
            items: cycle_items,
        },
        limits: MapLimits {
            paths: MAP_PATH_LIMIT as u32,
            languages: MAP_LANGUAGE_LIMIT as u32,
            components: MAP_COMPONENT_LIMIT as u32,
            boundaries_per_component: MAP_BOUNDARY_LIMIT as u32,
            boundaries_global: MAP_BOUNDARY_GLOBAL_LIMIT as u32,
            entry_points: MAP_ENTRY_LIMIT as u32,
            hotspots: 100,
            cycle_edges: MAP_CYCLE_EDGE_LIMIT as u32,
            cycles: MAP_CYCLE_LIMIT as u32,
            cycle_memberships: MAP_CYCLE_MEMBERSHIP_LIMIT as u32,
        },
        precision_notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::path::PathBuf;

    fn tmp_db(name: &str) -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("mmcg-queries-{}-{}.db", std::process::id(), name));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn search_batch_uses_one_snapshot_and_rejects_an_update_between_names() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("sample.rs"),
            "fn first() {}\nfn later() {}\n",
        )
        .unwrap();
        let database = root.path().join("mmcg.db");
        let mut store = Store::open(&database).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();
        let writer = rusqlite::Connection::open(&database).unwrap();
        let result = search_batch_using(
            &store,
            &["first", "later"],
            None,
            None,
            false,
            10,
            |index| {
                if index == 0 {
                    writer
                        .execute("DELETE FROM symbols WHERE name = 'later'", [])
                        .unwrap();
                    // The writer has committed, but every read within this batch still sees its starting snapshot.
                    assert_eq!(
                        search_bounded(&store, "later", None, None, false, 10)
                            .unwrap()
                            .total,
                        Some(1)
                    );
                }
            },
        );
        assert!(matches!(result, Err(SearchBatchError::SnapshotChanged)));
        assert_eq!(
            search_bounded(&store, "later", None, None, false, 10)
                .unwrap()
                .total,
            Some(0)
        );
    }

    #[test]
    fn change_class_rejects_an_index_update_during_comparison() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("sample.rs");
        std::fs::write(&source, "fn sample() {}\n").unwrap();
        let database = root.path().join("mmcg.db");
        let mut store = Store::open(&database).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();
        let second = Store::open(&database).unwrap();

        let result = classify_change_using(&store, root.path(), "sample.rs", || {
            second.set_meta("concurrent_update", "observed").unwrap();
        });
        assert_eq!(result.unwrap_err(), "snapshot_changed");
    }

    #[test]
    fn combined_history_and_graph_reject_mid_composition_history_drift() {
        let root = tempfile::tempdir().unwrap();
        let graph = crate::document_graph::test_support::write_snapshot(root.path(), false);
        let mut store = Store::open(root.path().join("mmcg.db")).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();

        let error = history_with_document_graph_using(
            &store,
            "decision",
            None,
            10,
            &graph,
            |store, path| {
                let checked = crate::document_graph::check_for_store(store, path)?;
                std::fs::write(root.path().join("docs/adr/0002.md"), "# New decision\n").unwrap();
                Ok(checked)
            },
        )
        .unwrap_err();
        assert!(matches!(error, HistoryDocumentGraphError::SnapshotChanged));
    }

    #[test]
    fn history_rejects_malformed_coverage_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("mmcg.db")).unwrap();
        store.replace_project_history(&[]).unwrap();

        store
            .set_meta("project_history_skipped", "not-a-count")
            .unwrap();
        assert!(history(&store, "decision", None, 10).is_err());

        store.set_meta("project_history_skipped", "0").unwrap();
        store
            .set_meta("project_history_truncated", "not-a-boolean")
            .unwrap();
        assert!(history(&store, "decision", None, 10).is_err());
    }

    #[test]
    fn history_marks_skipped_artifacts_as_incomplete_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("mmcg.db")).unwrap();
        store
            .replace_project_history(&[crate::store::ProjectHistoryEntry {
                path: "CONTEXT.md".into(),
                kind: "context".into(),
                title: "Stored decision".into(),
                body: "The durable boundary remains searchable.".into(),
            }])
            .unwrap();
        store.set_meta("project_history_skipped", "2").unwrap();
        store
            .set_meta("project_history_truncated", "false")
            .unwrap();

        let response = history(&store, "durable", None, 10).unwrap();

        assert_eq!(response.indexed_total, 1);
        assert_eq!(response.count, 1);
        assert!(!response.result_truncated);
        assert_eq!(response.skipped_artifacts, 2);
        assert!(response.truncated);
        assert_eq!(response.truncation_reason, Some("skipped_artifacts"));
    }

    #[test]
    fn history_redacts_secret_like_titles_and_excerpt_lines() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("mmcg.db")).unwrap();
        store
            .replace_project_history(&[
                crate::store::ProjectHistoryEntry {
                    path: "CONTEXT.md".into(),
                    kind: "context".into(),
                    title: "Deploy notes".into(),
                    body: "Deploy from main.\nThe password is swordfish\nDeploy token npm_abcdefghijklmnopqrstuvwx1234 for staging.".into(),
                },
                crate::store::ProjectHistoryEntry {
                    path: "docs/deploy.md".into(),
                    kind: "doc".into(),
                    title: "Deploy api key is 0123456789abcdef0123".into(),
                    body: "Deploy rules: password: at least 12 characters.".into(),
                },
            ])
            .unwrap();
        store.set_meta("project_history_skipped", "0").unwrap();
        store
            .set_meta("project_history_truncated", "false")
            .unwrap();

        let response = history(&store, "deploy", None, 10).unwrap();
        let text = serde_json::to_string(&response).unwrap();
        for secret in [
            "swordfish",
            "npm_abcdefghijklmnopqrstuvwx1234",
            "0123456789abcdef0123",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert!(text.contains("at least 12 characters"), "{text}");
        assert!(response.secret_lines_redacted >= 3, "{text}");
        assert_eq!(response.count, 2);
    }

    #[test]
    fn history_reports_an_unavailable_live_inventory_as_unknown() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("mmcg.db")).unwrap();
        store
            .replace_project_history(&[crate::store::ProjectHistoryEntry {
                path: "CONTEXT.md".into(),
                kind: "context".into(),
                title: "Stored decision".into(),
                body: "The durable boundary remains searchable.".into(),
            }])
            .unwrap();
        store
            .set_meta(
                "index_root",
                directory.path().join("missing-root").to_str().unwrap(),
            )
            .unwrap();

        let response = history(&store, "durable", None, 10).unwrap();

        assert_eq!(response.count, 1);
        assert_eq!(response.freshness, "unknown");
        assert_eq!(response.freshness_error, Some("index_root_unavailable"));
    }

    #[test]
    fn history_does_not_scan_an_index_root_outside_the_serve_boundary() {
        let authorized = tempfile::tempdir().unwrap();
        let unrelated = tempfile::tempdir().unwrap();
        let database = tempfile::tempdir().unwrap();
        let path = database.path().join("custom.db");
        {
            let mut writer = Store::open(&path).unwrap();
            writer
                .replace_project_history(&[crate::store::ProjectHistoryEntry {
                    path: "CONTEXT.md".into(),
                    kind: "context".into(),
                    title: "Stored decision".into(),
                    body: "The durable boundary remains searchable.".into(),
                }])
                .unwrap();
            writer
                .set_meta(
                    "index_root",
                    unrelated.path().canonicalize().unwrap().to_str().unwrap(),
                )
                .unwrap();
        }
        let store = Store::open_for_serve(&path, Some(authorized.path())).unwrap();

        let response = history(&store, "durable", None, 10).unwrap();

        assert_eq!(response.count, 1);
        assert_eq!(response.freshness, "unknown");
        assert_eq!(response.freshness_error, Some("index_root_mismatch"));
    }

    #[test]
    fn task_and_history_searches_report_bounded_page_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("mmcg.db")).unwrap();
        store
            .replace_project_history(&[
                crate::store::ProjectHistoryEntry {
                    path: ".mastermind/tasks/001-a/spec.md".into(),
                    kind: "task_spec".into(),
                    title: "First shared decision".into(),
                    body: "Shared boundary".into(),
                },
                crate::store::ProjectHistoryEntry {
                    path: ".mastermind/tasks/002-b/spec.md".into(),
                    kind: "task_spec".into(),
                    title: "Second shared decision".into(),
                    body: "Shared runtime".into(),
                },
            ])
            .unwrap();

        let task_page = tasks(&store, "shared", 1).unwrap();
        assert_eq!(task_page.indexed_total, 2);
        assert_eq!(task_page.count, 1);
        assert!(task_page.result_truncated);
        assert!(task_page.truncated);
        assert_eq!(task_page.row_limit, 1);
        assert_eq!(task_page.freshness, "unknown");
        assert_eq!(task_page.freshness_error, Some("index_root_missing"));
        assert_eq!(task_page.skipped_artifacts, 0);
        assert!(!task_page.corpus_truncated);

        let history_page = history(&store, "shared", None, 1).unwrap();
        assert_eq!(history_page.indexed_total, 2);
        assert_eq!(history_page.count, 1);
        assert!(history_page.result_truncated);
        assert!(!history_page.corpus_truncated);
        assert!(history_page.truncated);
        assert_eq!(history_page.truncation_reason, Some("top"));
        assert_eq!(history_page.freshness, "unknown");
        assert_eq!(history_page.freshness_error, Some("index_root_missing"));
    }

    #[test]
    fn dependency_queries_preserve_limitations_when_no_edges_are_found() {
        let path = tmp_db("empty_dependency_precision");
        let store = Store::open(&path).unwrap();
        let incoming = callers(&store, "missing", None, None, None).unwrap();
        let outgoing = callees(&store, "missing", None, None, None, None, None).unwrap();
        let affected = impact(&store, "missing", 2, None).unwrap();
        let candidates = unreferenced(&store, Some("function"), None, None).unwrap();
        assert_eq!(incoming.count, 0);
        assert_eq!(outgoing.count, 0);
        assert_eq!(affected.count, 0);
        assert!(!affected.truncated);
        assert_eq!(candidates.count, 0);
        for notes in [
            &incoming.precision_notes,
            &outgoing.precision_notes,
            &affected.precision_notes,
            &candidates.precision_notes,
        ] {
            assert!(notes
                .iter()
                .any(|note| note == "heuristic_name_resolution_without_compiler_types"));
            assert!(notes
                .iter()
                .any(|note| note == "empty_result_does_not_prove_no_dependencies"));
        }
        assert!(affected
            .precision_notes
            .iter()
            .any(|note| note == "impact_includes_calls_and_references"));
        assert!(candidates
            .precision_notes
            .iter()
            .any(|note| note == "unreferenced_candidates_are_not_proven_dead_code"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn dependency_queries_identify_calls_and_references_without_changing_defaults() {
        let path = tmp_db("reference_query_precision");
        let store = Store::open(&path).unwrap();
        let target = store
            .insert_symbol("callback", "function", "lib.rs", 1, 1, None, None)
            .unwrap();
        let registration = store
            .insert_symbol("register", "function", "lib.rs", 3, 5, None, None)
            .unwrap();
        store
            .insert_edge(registration, Some(target), "callback", "references", 4)
            .unwrap();
        let calls = callers(&store, "callback", None, None, None).unwrap();
        assert_eq!(calls.edge_kind, "calls");
        assert_eq!(calls.count, 0);
        assert!(calls.precision_notes.iter().any(
            |note| note == "function_value_and_macro_body_usages_require_edge_kind_references"
        ));
        let references = callers(&store, "callback", None, Some("references"), None).unwrap();
        assert_eq!(references.edge_kind, "references");
        assert_eq!(references.count, 1);
        assert_eq!(
            references.callers[0].precision.as_ref().unwrap().confidence,
            "medium"
        );
        assert!(references
            .precision_notes
            .iter()
            .any(|note| note == "references_do_not_prove_invocation"));
        let outgoing = callees(
            &store,
            "register",
            None,
            Some("references"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(outgoing.edge_kind, "references");
        assert_eq!(outgoing.count, 1);
        assert_eq!(
            outgoing.edge_precision.unwrap().target_resolution,
            "name_based_candidates"
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn callees_requires_selection_for_duplicate_definitions() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("first.rs"),
            "fn process() { first_leaf(); }\nfn first_leaf() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("second.rs"),
            "fn process() { second_leaf(); }\nfn second_leaf() {}\n",
        )
        .unwrap();
        let mut store = Store::open(root.path().join("mmcg.db")).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();

        let ambiguous = callees(&store, "process", None, None, None, None, None).unwrap();
        assert!(matches!(
            ambiguous.match_status,
            CalleesMatchStatus::Ambiguous
        ));
        assert!(ambiguous.matched.is_none());
        assert!(ambiguous.edge_precision.is_none());
        assert_eq!(ambiguous.name_collision, 2);
        assert_eq!(ambiguous.count, 0);
        assert!(ambiguous.callees.is_empty());
        assert_eq!(
            ambiguous
                .candidates
                .iter()
                .map(|candidate| (candidate.file.as_str(), candidate.line))
                .collect::<Vec<_>>(),
            vec![("first.rs", 1), ("second.rs", 1)]
        );

        let selected =
            callees(&store, "process", None, None, Some("second.rs"), None, None).unwrap();
        assert!(matches!(selected.match_status, CalleesMatchStatus::Matched));
        assert_eq!(selected.name_collision, 2);
        assert_eq!(selected.matched.unwrap().file, "second.rs");
        assert_eq!(selected.count, 1);
        assert_eq!(selected.callees[0].name, "second_leaf");

        let missing = callees(
            &store,
            "process",
            None,
            None,
            Some("missing.rs"),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(missing.match_status, CalleesMatchStatus::NotFound));
        assert!(missing.matched.is_none());
        assert!(missing.candidates.is_empty());
        assert!(missing.callees.is_empty());

        let unique = callees(&store, "first_leaf", None, None, None, None, None).unwrap();
        assert!(matches!(unique.match_status, CalleesMatchStatus::Matched));
        assert!(unique.matched.is_some());
        assert!(unique.callees.is_empty());
    }

    #[test]
    fn callees_selects_same_file_declarations_by_start_line() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("modules.rs"),
            "mod first {\n    fn process() { first_leaf(); }\n}\n\
             mod second {\n    fn process() { second_leaf(); }\n}\n",
        )
        .unwrap();
        let mut store = Store::open(root.path().join("mmcg.db")).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();
        let ambiguous = callees(
            &store,
            "process",
            None,
            None,
            Some("modules.rs"),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(
            ambiguous.match_status,
            CalleesMatchStatus::Ambiguous
        ));
        assert!(ambiguous.matched.is_none());
        assert_eq!(ambiguous.candidates.len(), 2);

        let selected = callees(
            &store,
            "process",
            None,
            None,
            Some("modules.rs"),
            Some(5),
            None,
        )
        .unwrap();
        assert!(matches!(selected.match_status, CalleesMatchStatus::Matched));
        assert_eq!(selected.matched.unwrap().line, 5);
        assert_eq!(selected.callees[0].name, "second_leaf");

        let wrong_line = callees(
            &store,
            "process",
            None,
            None,
            Some("modules.rs"),
            Some(6),
            None,
        )
        .unwrap();
        assert!(matches!(
            wrong_line.match_status,
            CalleesMatchStatus::NotFound
        ));
        assert!(wrong_line.callees.is_empty());
    }

    #[test]
    fn callees_preserves_language_and_edge_kind_filters() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("lib.rs"),
            "fn process() { rust_leaf(); }\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("app.py"),
            "def process():\n    from helpers import python_leaf\n    python_leaf()\n",
        )
        .unwrap();
        let mut store = Store::open(root.path().join("mmcg.db")).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();

        let selected = callees(&store, "process", Some("python"), None, None, None, None).unwrap();
        assert!(matches!(selected.match_status, CalleesMatchStatus::Matched));
        assert_eq!(selected.name_collision, 1);
        assert_eq!(selected.matched.unwrap().file, "app.py");
        assert_eq!(selected.callees[0].name, "python_leaf");

        let imports = callees(
            &store,
            "process",
            Some("python"),
            Some("imports"),
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(imports.count, 0);
        assert!(imports.callees.is_empty());
    }

    #[test]
    fn callees_does_not_collapse_partial_declarations_before_selection() {
        let root = tempfile::tempdir().unwrap();
        for file in ["First.cs", "Second.cs"] {
            std::fs::write(
                root.path().join(file),
                "namespace Shared { partial class Processor {} }\n",
            )
            .unwrap();
        }
        let mut store = Store::open(root.path().join("mmcg.db")).unwrap();
        crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .unwrap();

        let collapsed = search(&store, "Processor", None, Some("csharp"), true).unwrap();
        assert_eq!(collapsed.results.len(), 1);
        assert_eq!(collapsed.results[0].locations.as_ref().unwrap().len(), 2);
        let ambiguous = callees(&store, "Processor", None, None, None, None, None).unwrap();
        assert!(matches!(
            ambiguous.match_status,
            CalleesMatchStatus::Ambiguous
        ));
        assert!(ambiguous.matched.is_none());
        assert_eq!(ambiguous.candidates.len(), 2);
        assert!(ambiguous
            .candidates
            .iter()
            .all(|candidate| candidate.locations.is_none()));
    }

    #[test]
    fn callees_bounds_candidates_without_hiding_an_exact_selection() {
        let path = tmp_db("callees_response_limits");
        let store = Store::open(&path).unwrap();
        for (name, file) in [
            ("process", "src/a.rs"),
            ("process", "src/b.rs"),
            ("process", "src/c.rs"),
        ] {
            let definition = store
                .insert_symbol(name, "function", file, 1, 3, None, None)
                .unwrap();
            if file == "src/c.rs" {
                for (callee, line) in [("alpha", 1), ("beta", 2), ("gamma", 3)] {
                    store
                        .insert_edge(definition, None, callee, "calls", line)
                        .unwrap();
                }
            }
        }

        let ambiguous = callees(&store, "process", None, None, None, None, Some(2)).unwrap();
        assert!(matches!(
            ambiguous.match_status,
            CalleesMatchStatus::Ambiguous
        ));
        assert_eq!(ambiguous.name_collision, 3);
        assert_eq!(ambiguous.candidate_total, 3);
        assert_eq!(ambiguous.candidate_count, 2);
        assert!(ambiguous.candidates_truncated);
        assert_eq!(ambiguous.total, 0);
        assert!(!ambiguous.truncated);

        let selected = callees(
            &store,
            "process",
            None,
            None,
            Some("src/c.rs"),
            None,
            Some(2),
        )
        .unwrap();
        assert!(matches!(selected.match_status, CalleesMatchStatus::Matched));
        assert_eq!(selected.file.as_deref(), Some("src/c.rs"));
        assert_eq!(selected.name_collision, 3);
        assert_eq!(selected.candidate_total, 1);
        assert_eq!(selected.candidate_count, 1);
        assert!(!selected.candidates_truncated);
        assert_eq!(selected.total, 3);
        assert_eq!(selected.count, 2);
        assert!(selected.truncated);
        assert_eq!(selected.row_limit, Some(2));
        assert_eq!(
            selected
                .callees
                .iter()
                .map(|callee| callee.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );

        let complete =
            callees(&store, "process", None, None, Some("src/c.rs"), None, None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    fn verified_concept_freshness() -> ConceptFreshness {
        ConceptFreshness {
            status: "fresh".to_string(),
            extractor_contract: crate::indexer::EXTRACTOR_CONTRACT_VERSION.to_string(),
            normalization_contract: crate::store::CONCEPT_NORMALIZATION_VERSION.to_string(),
        }
    }

    #[test]
    fn concept_request_validation_never_admits_raw_fts_syntax() {
        assert_eq!(
            concept_match_query(&validate_concept_request("foo OR bar", 10).unwrap()),
            "\"foo\" AND \"or\" AND \"bar\""
        );
        for invalid in ["", "---", "foo\0bar", "foo\nbar", "foo\tbar", "foo\rbar"] {
            assert_eq!(
                validate_concept_request(invalid, 10),
                Err(ConceptError::InvalidArguments)
            );
        }
        let too_many_terms = (0..17)
            .map(|index| format!("term{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            validate_concept_request(&too_many_terms, 10),
            Err(ConceptError::InvalidArguments)
        );
        assert_eq!(
            validate_concept_request(
                "a an the this that these those to for of from in on at by with into",
                10
            ),
            Err(ConceptError::InvalidArguments)
        );
        assert_eq!(
            validate_concept_request(&"a".repeat(65), 10),
            Err(ConceptError::InvalidArguments)
        );
        for top in [0, 51] {
            assert_eq!(
                validate_concept_request("handler", top),
                Err(ConceptError::InvalidArguments)
            );
        }
    }

    fn concept_symbols(names: &[&str]) -> Store {
        let store = Store::open_ephemeral().unwrap();
        for (index, name) in names.iter().enumerate() {
            store
                .insert_symbol(
                    name,
                    "function",
                    &format!("src/p{index}.rs"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
        }
        store.finalize_index_contracts_current().unwrap();
        store
    }

    #[test]
    fn concept_partial_grammar_cannot_supply_the_minimum_domain_evidence() {
        let store = concept_symbols(&["amber_birch_cedar_for", "amber_to_the_in_for"]);
        let response = concept_verified(
            &store,
            "amber birch cedar to the in for quartz",
            1,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(
            response.query_terms,
            ["amber", "birch", "cedar", "to", "the", "in", "for", "quartz"]
        );
        assert_eq!(
            response.ranking_terms,
            ["amber", "birch", "cedar", "quartz"]
        );
        assert_eq!(response.minimum_matched_terms, 4);
        assert_eq!(response.minimum_ranking_terms, 3);
        assert_eq!(response.indexed_total, 1);
        assert_eq!(response.count, 1);
        assert_eq!(response.candidates[0].name, "amber_birch_cedar_for");
        assert_eq!(
            response.candidates[0].matched_terms,
            ["amber", "birch", "cedar", "for"]
        );
        assert_eq!(response.truncation_reason, None);
        let all_grammar = concept_verified(
            &store,
            "to the",
            5,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(all_grammar.ranking_terms, ["to", "the"]);
        assert_eq!(all_grammar.candidates[0].name, "amber_to_the_in_for");
    }

    #[test]
    fn concept_stemming_keeps_full_matches_ahead_of_partial_supplements() {
        let store = concept_symbols(&["serve_concept_handler", "serve_handler", "other_concept"]);
        let response = concept_verified(
            &store,
            "serving concepts",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(response.match_mode, ConceptMatchMode::AllTerms);
        assert_eq!(response.minimum_matched_terms, 2);
        assert_eq!(response.indexed_total, 1);
        assert_eq!(response.candidates[0].name, "serve_concept_handler");
        assert_eq!(
            response.candidates[0].matched_terms,
            ["serving", "concepts"]
        );

        let strict = concept_verified(
            &store,
            "serving concepts handler",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(strict.match_mode, ConceptMatchMode::AllAndPartialTerms);
        assert_eq!(strict.indexed_total, 2);
        assert_eq!(strict.candidates[0].matched_terms.len(), 3);
        assert_eq!(strict.candidates[0].name, "serve_concept_handler");
        assert_eq!(strict.candidates[1].name, "serve_handler");
        let page = concept_verified(
            &store,
            "serving concepts handler",
            1,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(page.indexed_total, 2);
        assert_eq!(page.candidates, strict.candidates[..1]);
        assert_eq!(page.truncation_reason, Some("top"));
    }

    #[test]
    fn concept_partial_matches_apply_floor_and_count_before_the_ranked_limit() {
        let store = concept_symbols(&["amber_birch_cedar", "amber_birch", "amber_cedar", "amber"]);
        let response = concept_verified(
            &store,
            "amber birch cedar quartz",
            2,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(response.match_mode, ConceptMatchMode::PartialTerms);
        assert_eq!(response.minimum_matched_terms, 2);
        assert_eq!(response.indexed_total, 3);
        assert_eq!(response.count, 2);
        assert_eq!(response.truncation_reason, Some("top"));
        assert_eq!(response.candidates[0].name, "amber_birch_cedar");
        assert_eq!(
            response.candidates[0].matched_terms,
            ["amber", "birch", "cedar"]
        );
        assert!(response
            .candidates
            .iter()
            .all(|candidate| candidate.matched_terms.len() >= 2));

        let stricter = concept_verified(
            &store,
            "amber birch cedar dogwood quartz",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(stricter.minimum_matched_terms, 3);
        assert_eq!(stricter.indexed_total, 1);
        assert_eq!(stricter.candidates[0].name, "amber_birch_cedar");
        assert!(!stricter.truncated);
    }

    #[test]
    fn concept_same_stem_terms_cannot_inflate_the_fallback_floor() {
        let store = concept_symbols(&["concept_handler"]);
        let response = concept_verified(
            &store,
            "concept concepts missing",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(response.query_terms, ["concept", "missing"]);
        assert_eq!(response.minimum_matched_terms, 2);
        assert_eq!(response.match_mode, ConceptMatchMode::AllTerms);
        assert_eq!(response.indexed_total, 0);
        assert!(response.candidates.is_empty());

        let partial = concept_verified(
            &store,
            "concept concepts absent missing",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(partial.query_terms, ["concept", "absent", "missing"]);
        assert_eq!(partial.match_mode, ConceptMatchMode::PartialTerms);
        assert_eq!(partial.minimum_matched_terms, 2);
        assert_eq!(partial.indexed_total, 0);
        assert!(partial.candidates.is_empty());
    }

    #[test]
    fn concept_operator_words_remain_literal_in_fts_matches() {
        let store = concept_symbols(&["amber_or_quartz", "amber", "quartz"]);
        let response = concept_verified(
            &store,
            "amber OR quartz",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(response.match_mode, ConceptMatchMode::AllTerms);
        assert_eq!(response.query_terms, ["amber", "or", "quartz"]);
        assert_eq!(response.indexed_total, 1);
        assert_eq!(response.candidates[0].name, "amber_or_quartz");
    }

    #[test]
    fn concept_ranking_applies_exact_path_sort_before_limit() {
        let path = tmp_db("concept_path_sort");
        let store = Store::open(&path).unwrap();
        for index in (0..100).rev() {
            store
                .insert_symbol(
                    "handler",
                    "function",
                    &format!("src/p{index:03}.rs"),
                    1,
                    2,
                    Some("fn handler()"),
                    None,
                )
                .unwrap();
        }
        store.finalize_index_contracts_current().unwrap();

        let response = concept_verified(
            &store,
            "handler",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(response.schema_version, 5);
        assert_eq!(response.indexed_total, 100);
        assert_eq!(response.count, 10);
        assert!(response.result_truncated);
        assert_eq!(response.unsafe_candidates_omitted, 0);
        assert!(response.truncated);
        assert_eq!(response.truncation_reason, Some("top"));
        let expected = (0..10)
            .map(|index| format!("src/p{index:03}.rs"))
            .collect::<Vec<_>>();
        let paths = response
            .candidates
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(paths, expected);
        store.finalize_index_contracts_current().unwrap();
        let rebuilt = concept_verified(
            &store,
            "handler",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(rebuilt.candidates, response.candidates);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_json_fields_preserve_repository_identity_for_serde_escaping() {
        let path = tmp_db("concept_raw_json_fields");
        let store = Store::open(&path).unwrap();
        let hostile_name = "handler](https://evil.example)<a>`\u{1b}\u{7}\u{202e}";
        let hostile_path = "src/](file://evil)/<b>`handler.rs";
        store
            .insert_symbol(
                hostile_name,
                "function",
                hostile_path,
                7,
                8,
                Some("fn handler()"),
                None,
            )
            .unwrap();
        store.finalize_index_contracts_current().unwrap();

        let response = concept_verified(
            &store,
            "handler",
            10,
            store.data_version().unwrap(),
            verified_concept_freshness(),
        )
        .unwrap();
        assert_eq!(response.indexed_total, 1);
        assert_eq!(response.count, 1);
        assert!(!response.result_truncated);
        assert_eq!(response.unsafe_candidates_omitted, 0);
        assert!(!response.truncated);
        assert_eq!(response.truncation_reason, None);
        let candidate = response.candidates.first().unwrap();
        assert_eq!(candidate.name, hostile_name);
        assert_eq!(candidate.path, hostile_path);
        assert_eq!(candidate.citation, format!("{hostile_path}:7"));
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\\u001b"));
        assert!(json.contains("\\u0007"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_snapshot_rejects_a_writer_after_the_freshness_token() {
        let path = tmp_db("concept_snapshot_race");
        let store = Store::open(&path).unwrap();
        store
            .insert_symbol(
                "ready_handler",
                "function",
                "src/ready.rs",
                1,
                2,
                Some("fn ready_handler()"),
                None,
            )
            .unwrap();
        store.finalize_index_contracts_current().unwrap();
        let expected_data_version = store.data_version().unwrap();

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end)
                 VALUES ('late_handler', 'function', 'src/late.rs', 1, 2)",
                [],
            )
            .unwrap();
        drop(writer);

        let result = concept_verified(
            &store,
            "ready",
            10,
            expected_data_version,
            verified_concept_freshness(),
        );
        assert_eq!(result, Err(ConceptError::SnapshotChanged));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_query_budget_interrupts_without_partial_candidates() {
        let path = tmp_db("concept_budget");
        let store = Store::open(&path).unwrap();
        for index in 0..2_000 {
            store
                .insert_symbol(
                    &format!("common_handler_{index}"),
                    "function",
                    &format!("src/handler_{index}.rs"),
                    1,
                    2,
                    Some("fn common_handler()"),
                    None,
                )
                .unwrap();
        }
        store.finalize_index_contracts_current().unwrap();
        for query in ["common", "common handler missing"] {
            assert!(!store.push_work_budget(crate::store::WorkBudget {
                deadline: None,
                op_ticks: Some(1),
            }));
            let result = concept_verified(
                &store,
                query,
                50,
                store.data_version().unwrap(),
                verified_concept_freshness(),
            );
            assert_eq!(result, Err(ConceptError::WorkLimitExceeded));
            assert!(store.interrupt_source().is_some());
            store.pop_work_budget();
            let _ = store.take_interrupt_source();
        }
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn impact_terminates_on_cycles_and_reports_truncation() {
        let path = tmp_db("impact_cycle_termination");
        let store = Store::open(&path).unwrap();
        let a = store
            .insert_symbol("a", "function", "x.py", 1, 2, None, None)
            .unwrap();
        let b = store
            .insert_symbol("b", "function", "x.py", 3, 4, None, None)
            .unwrap();
        store.insert_edge(a, Some(b), "b", "calls", 1).unwrap();
        store.insert_edge(b, Some(a), "a", "calls", 3).unwrap();

        let response = impact(&store, "a", 10, None).unwrap();
        assert!(!response.truncated);
        assert_eq!(response.total, response.count);
        assert_eq!(response.language, None);
        assert_eq!(response.row_limit, IMPACT_ROW_LIMIT as u32);
        let names: Vec<&str> = response
            .impact
            .iter()
            .map(|entry| entry.symbol.name.as_str())
            .collect();
        assert!(names.contains(&"b"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_reports_exact_limit_and_scopes_seed_kinds_by_language() {
        use crate::store::{PendingEdge, PendingFile, PendingSymbol};

        let path = tmp_db("impact_exact_language_scope");
        let mut store = Store::open(&path).unwrap();
        let symbol = |name: &str, kind: &str, line: u32| PendingSymbol {
            name: name.to_string(),
            kind: kind.to_string(),
            line_start: line,
            line_end: line,
            signature: None,
            parent_index: None,
            decorators: None,
        };
        let edge = |from_index: usize, target_kind: &str| PendingEdge {
            from_index,
            to_name: "target".to_string(),
            to_path: None,
            to_type: None,
            target_kind: Some(target_kind.to_string()),
            kind: "calls".to_string(),
            line: 1,
        };

        store
            .commit_file(PendingFile {
                path: "src/target.rs".to_string(),
                mtime: 1,
                content_sha256: "rust-target".to_string(),
                language: "rust".to_string(),
                symbols: vec![symbol("target", "function", 1)],
                edges: Vec::new(),
            })
            .unwrap();
        store
            .commit_file(PendingFile {
                path: "src/target.py".to_string(),
                mtime: 1,
                content_sha256: "python-target".to_string(),
                language: "python".to_string(),
                symbols: vec![symbol("target", "method", 1)],
                edges: Vec::new(),
            })
            .unwrap();
        store
            .commit_file(PendingFile {
                path: "src/callers.rs".to_string(),
                mtime: 1,
                content_sha256: "rust-callers".to_string(),
                language: "rust".to_string(),
                symbols: vec![
                    symbol("good_a", "function", 1),
                    symbol("good_b", "function", 2),
                    symbol("wrong_kind", "function", 3),
                ],
                edges: vec![edge(0, "function"), edge(1, "function"), edge(2, "method")],
            })
            .unwrap();

        let exact = impact_with_row_limit(&store, "target", 1, Some("rust"), 2).unwrap();
        assert_eq!(exact.language.as_deref(), Some("rust"));
        assert_eq!(exact.name_collision, 1);
        assert_eq!(exact.total, 2);
        assert_eq!(exact.count, 2);
        assert!(!exact.truncated);
        assert!(exact
            .impact
            .iter()
            .all(|entry| entry.symbol.name != "wrong_kind"));

        store
            .commit_file(PendingFile {
                path: "src/more.rs".to_string(),
                mtime: 1,
                content_sha256: "rust-more".to_string(),
                language: "rust".to_string(),
                symbols: vec![symbol("good_c", "function", 1)],
                edges: vec![edge(0, "function")],
            })
            .unwrap();
        let overflow = impact_with_row_limit(&store, "target", 1, Some("rust"), 2).unwrap();
        assert_eq!(overflow.total, 3);
        assert_eq!(overflow.count, 2);
        assert!(overflow.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn impact_max_depth_8_matches_advertised_contract() {
        let path = tmp_db("impact_depth_8");
        let store = Store::open(&path).unwrap();
        // Chain: h1 calls seed, h2 calls h1, ..., h9 calls h8 — depth k
        // reaches exactly h1..=hk.
        let mut prev = "seed".to_string();
        for index in 1..=9u32 {
            let name = format!("h{index}");
            let id = store
                .insert_symbol(&name, "function", "x.py", index, index + 1, None, None)
                .unwrap();
            store.insert_edge(id, None, &prev, "calls", 1).unwrap();
            prev = name;
        }

        let response = impact(&store, "seed", 8, None).unwrap();
        let names: Vec<&str> = response
            .impact
            .iter()
            .map(|entry| entry.symbol.name.as_str())
            .collect();
        assert!(
            names.contains(&"h8"),
            "max_depth=8 must reach h8: {names:?}"
        );
        assert!(
            !names.contains(&"h9"),
            "h9 is 9 hops away, beyond max_depth=8: {names:?}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_scope_is_lexical_and_exact() {
        assert_eq!(normalize_map_path("./src//app").unwrap(), "src/app");
        assert_eq!(normalize_map_path("src\\app").unwrap(), "src/app");
        assert!(normalize_map_path("../src").is_err());
        assert!(normalize_map_path("/src").is_err());
        assert!(normalize_map_path("C:\\src").is_err());
        assert!(normalize_map_path("src/\u{1b}bad").is_err());

        let path = tmp_db("project_map_literal_scope");
        let store = Store::open(&path).unwrap();
        for file in [
            "src/%dir/a.rs",
            "src/%directory/b.rs",
            "src/_dir/c.rs",
            "src/xdir/d.rs",
            "outside.rs",
        ] {
            store.upsert_file(file, 1, 1).unwrap();
        }
        let wanted = store
            .insert_symbol(
                "wanted",
                "function",
                "src/%dir/a.rs",
                1,
                3,
                Some("fn wanted()"),
                None,
            )
            .unwrap();
        let wrong = store
            .insert_symbol("wrong", "function", "src/%directory/b.rs", 1, 3, None, None)
            .unwrap();
        let caller_a = store
            .insert_symbol("caller_a", "function", "outside.rs", 1, 3, None, None)
            .unwrap();
        let caller_b = store
            .insert_symbol("caller_b", "function", "outside.rs", 5, 7, None, None)
            .unwrap();
        store
            .insert_edge(caller_a, Some(wanted), "wanted", "calls", 2)
            .unwrap();
        store
            .insert_edge(caller_a, Some(wrong), "wrong", "calls", 3)
            .unwrap();
        store
            .insert_edge(caller_b, Some(wrong), "wrong", "calls", 6)
            .unwrap();

        let percent = serde_json::to_value(
            project_map_with_options(&store, "src/%dir", 2, 1, false).unwrap(),
        )
        .unwrap();
        assert_eq!(percent["files"]["total"], 1);
        assert_eq!(percent["hotspots"]["items"][0]["name"], "wanted");
        assert_eq!(
            percent["components"]["items"][0]["boundaries"]["items"][0]["name"],
            "wanted"
        );
        let underscore = serde_json::to_value(
            project_map_with_options(&store, "src/_dir", 2, 1, false).unwrap(),
        )
        .unwrap();
        assert_eq!(underscore["files"]["total"], 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_is_deterministic_and_labels_entry_points() {
        let path = tmp_db("project_map");
        let store = Store::open(&path).unwrap();
        store.upsert_file("src/main.rs", 1, 1).unwrap();
        store.upsert_file("src/lib.rs", 1, 1).unwrap();
        store.upsert_file("src/app/mod.rs", 1, 1).unwrap();
        store.upsert_file("src/application/main.rs", 1, 1).unwrap();

        let first = serde_json::to_value(
            project_map_with_options(&store, "src/app", 2, 20, false).unwrap(),
        )
        .unwrap();
        let second = serde_json::to_value(
            project_map_with_options(&store, "src/app", 2, 20, false).unwrap(),
        )
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(first["scope"]["kind"], "directory");
        assert_eq!(first["files"]["total"], 1);
        assert_eq!(
            first["entry_points"]["items"][0]["classification"],
            "heuristic"
        );
        assert_eq!(first["entry_points"]["items"][0]["file"], "src/app/mod.rs");

        let file = serde_json::to_value(
            project_map_with_options(&store, "src/main.rs", 2, 20, false).unwrap(),
        )
        .unwrap();
        assert_eq!(file["scope"]["kind"], "file");
        assert_eq!(file["components"]["items"][0]["path"], "src/main.rs");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_labels_entry_point_output_limit() {
        let path = tmp_db("project_map_entry_point_limit");
        let store = Store::open(&path).unwrap();
        for index in 0..=MAP_ENTRY_LIMIT {
            store
                .upsert_file(&format!("src/app/n{index:02}/main.rs"), 1, 1)
                .unwrap();
        }

        let map = project_map_with_options(
            &store,
            "src",
            1,
            (MAP_ENTRY_LIMIT + 1).try_into().unwrap(),
            false,
        )
        .unwrap();
        assert!(map.is_partial());
        assert_eq!(map.truncation_reasons(), vec!["entry_point_limit"]);
        let value = serde_json::to_value(map).unwrap();
        assert_eq!(value["components"]["truncated"], false);
        assert_eq!(value["entry_points"]["total"], (MAP_ENTRY_LIMIT + 1) as u32);
        assert_eq!(value["entry_points"]["returned"], MAP_ENTRY_LIMIT as u32);
        assert_eq!(value["entry_points"]["truncated"], true);
        assert_eq!(
            value["entry_points"]["truncation_reason"],
            "entry_point_limit"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_production_only_excludes_non_production_paths() {
        let path = tmp_db("project_map_production_only");
        let store = Store::open(&path).unwrap();
        for file in [
            "src/main.rs",
            "src/core/service.rs",
            "src/core/test_helpers/service.py",
            "src/core/service_test.py",
            "src/core/widget.test.ts",
            "src/core/DatabaseTest.cpp",
            "src/core/service_tests.rs",
            "src/core/widget.tests.js",
            "src/core/service_tests_helper.rs",
            "src/core/contests.rs",
            "tests/fixture/main.rs",
            "examples/demo.rs",
            "evals/runner.py",
        ] {
            store.upsert_file(file, 1, 1).unwrap();
        }
        let production = store
            .insert_symbol(
                "production_target",
                "function",
                "src/core/service.rs",
                1,
                3,
                None,
                None,
            )
            .unwrap();
        let fixture = store
            .insert_symbol(
                "fixture_target",
                "function",
                "tests/fixture/main.rs",
                1,
                3,
                None,
                None,
            )
            .unwrap();
        let helper = store
            .insert_symbol(
                "helper_target",
                "function",
                "src/core/test_helpers/service.py",
                1,
                3,
                None,
                None,
            )
            .unwrap();
        let caller = store
            .insert_symbol("caller", "function", "src/main.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(production), "production_target", "calls", 2)
            .unwrap();
        store
            .insert_edge(caller, Some(fixture), "fixture_target", "calls", 3)
            .unwrap();
        store
            .insert_edge(caller, Some(helper), "helper_target", "calls", 4)
            .unwrap();

        for (name, file) in [
            ("plural_rust_test", "src/core/service_tests.rs"),
            ("plural_js_test", "src/core/widget.tests.js"),
            ("plural_helper_control", "src/core/service_tests_helper.rs"),
            ("contests_control", "src/core/contests.rs"),
        ] {
            let target = store
                .insert_symbol(name, "function", file, 1, 3, None, None)
                .unwrap();
            store
                .insert_edge(caller, Some(target), name, "calls", 2)
                .unwrap();
        }
        let all =
            serde_json::to_value(project_map_with_options(&store, ".", 2, 20, false).unwrap())
                .unwrap();
        assert_eq!(all["files"]["total"], 13);
        let all_rendered = serde_json::to_string(&all).unwrap();
        assert!(all_rendered.contains("plural_rust_test"));
        assert!(all_rendered.contains("plural_js_test"));
        let value =
            serde_json::to_value(project_map_with_options(&store, ".", 2, 20, true).unwrap())
                .unwrap();
        assert_eq!(value["scope"]["production_only"], true);
        assert_eq!(value["files"]["total"], 5);
        let rendered = serde_json::to_string(&value).unwrap();
        assert!(!rendered.contains("tests/fixture"));
        assert!(!rendered.contains("examples/demo"));
        assert!(!rendered.contains("evals/runner"));
        assert!(!rendered.contains("service_test.py"));
        assert!(!rendered.contains("widget.test.ts"));
        assert!(!rendered.contains("DatabaseTest.cpp"));
        assert!(rendered.contains("production_target"));
        assert!(rendered.contains("test_helpers/service.py"));
        assert!(rendered.contains("helper_target"));
        assert!(rendered.contains("plural_helper_control"));
        assert!(rendered.contains("contests_control"));
        assert!(!rendered.contains("plural_rust_test"));
        assert!(!rendered.contains("plural_js_test"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_schema_v1_is_exact_and_components_are_relative() {
        let path = tmp_db("project_map_schema");
        let store = Store::open(&path).unwrap();
        for file in ["src/app/main.rs", "src/app/nested/lib.rs", "outside.rs"] {
            store.upsert_file(file, 1, 1).unwrap();
        }
        let target = store
            .insert_symbol(
                "target",
                "function",
                "src/app/main.rs",
                10,
                12,
                Some("fn target()"),
                None,
            )
            .unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(target), "target", "calls", 2)
            .unwrap();

        let value =
            serde_json::to_value(project_map_with_options(&store, "src", 1, 20, false).unwrap())
                .unwrap();
        let top_keys = value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            top_keys,
            [
                "components",
                "cycles",
                "entry_points",
                "files",
                "hotspots",
                "languages",
                "limits",
                "precision_notes",
                "schema_version",
                "scope",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        let limits = value["limits"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            limits,
            [
                "boundaries_global",
                "boundaries_per_component",
                "components",
                "cycle_edges",
                "cycle_memberships",
                "cycles",
                "entry_points",
                "hotspots",
                "languages",
                "paths",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        assert_eq!(value["components"]["items"][0]["path"], "app");
        let hotspot_keys = value["hotspots"]["items"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            value["hotspots"]["items"][0]["edge_precision"]["confidence"],
            "medium"
        );
        assert_eq!(
            value["hotspots"]["items"][0]["edge_precision"]["target_resolution"],
            "name_based_candidates"
        );
        assert_eq!(
            hotspot_keys,
            [
                "edge_precision",
                "file",
                "in_degree",
                "kind",
                "line",
                "name",
                "name_collision",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        );
        let file = serde_json::to_value(
            project_map_with_options(&store, "src/app/main.rs", 2, 20, false).unwrap(),
        )
        .unwrap();
        assert_eq!(file["components"]["items"][0]["path"], "src/app/main.rs");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_reports_exact_top_and_top_probe_truthfully() {
        let path = tmp_db("project_map_top_probe");
        let store = Store::open(&path).unwrap();
        store.upsert_file("src/lib.rs", 1, 1).unwrap();
        store.upsert_file("outside.rs", 1, 1).unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 3, None, None)
            .unwrap();
        for (index, name) in ["alpha", "beta", "gamma"].into_iter().enumerate() {
            let target = store
                .insert_symbol(
                    name,
                    "function",
                    "src/lib.rs",
                    index as u32 + 1,
                    index as u32 + 1,
                    None,
                    None,
                )
                .unwrap();
            store
                .insert_edge(caller, Some(target), name, "calls", index as u32 + 1)
                .unwrap();
        }

        let exact =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 3, false).unwrap())
                .unwrap();
        assert_eq!(exact["hotspots"]["total"], 3);
        assert_eq!(exact["hotspots"]["truncated"], false);
        assert!(exact["hotspots"].get("truncation_reason").is_none());

        let probed =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 2, false).unwrap())
                .unwrap();
        assert!(probed["hotspots"]["total"].is_null());
        assert_eq!(probed["hotspots"]["returned"], 2);
        assert_eq!(probed["hotspots"]["truncated"], true);
        assert_eq!(probed["hotspots"]["truncation_reason"], "top_probe");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_propagates_path_aggregation_truncation() {
        let path = tmp_db("project_map_path_limit");
        let store = Store::open(&path).unwrap();
        store
            .seed_files(
                (0..=MAP_PATH_LIMIT).map(|index| format!("src/f{index:05}.rs")),
                1,
            )
            .unwrap();

        let value =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap();
        assert_eq!(value["scope"]["aggregation_paths_truncated"], true);
        for section in ["files", "languages", "components", "entry_points"] {
            assert!(value[section]["total"].is_null());
            assert_eq!(value[section]["truncated"], true);
            assert_eq!(value[section]["truncation_reason"], "path_work_limit");
        }
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_skips_cycles_when_scoped_edge_probe_overflows() {
        let path = tmp_db("project_map_cycle_limit");
        let store = Store::open(&path).unwrap();
        let mut sources = Vec::new();
        for index in 0..225 {
            let file = format!("src/source{index:03}.rs");
            store.upsert_file(&file, 1, 1).unwrap();
            sources.push(
                store
                    .insert_symbol("<module>", "module", &file, 1, 2, None, None)
                    .unwrap(),
            );
        }
        for index in 0..225 {
            let file = format!("src/target{index:03}.rs");
            store.upsert_file(&file, 1, 1).unwrap();
            store
                .insert_symbol("target", "function", &file, 1, 2, None, None)
                .unwrap();
        }
        for source in sources {
            store
                .insert_edge(source, None, "target", "imports", 1)
                .unwrap();
        }

        let value =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap();
        assert!(value["cycles"]["total"].is_null());
        assert_eq!(value["cycles"]["returned"], 0);
        assert_eq!(value["cycles"]["truncated"], true);
        assert_eq!(value["cycles"]["truncation_reason"], "work_limit");
        assert!(value["precision_notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["code"] == "work_limit"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_labels_cycle_count_and_membership_limits() {
        let count_path = tmp_db("project_map_cycle_count_output_limit");
        let count_store = Store::open(&count_path).unwrap();
        for index in 0..=MAP_CYCLE_LIMIT {
            let left_file = format!("src/cycle{index:02}/left.rs");
            let right_file = format!("src/cycle{index:02}/right.rs");
            let left_name = format!("left_{index}");
            let right_name = format!("right_{index}");
            count_store.upsert_file(&left_file, 1, 1).unwrap();
            count_store.upsert_file(&right_file, 1, 1).unwrap();
            let left = count_store
                .insert_symbol(&left_name, "module", &left_file, 1, 1, None, None)
                .unwrap();
            let right = count_store
                .insert_symbol(&right_name, "module", &right_file, 1, 1, None, None)
                .unwrap();
            count_store
                .insert_edge(left, Some(right), &right_name, "imports", 1)
                .unwrap();
            count_store
                .insert_edge(right, Some(left), &left_name, "imports", 1)
                .unwrap();
        }
        let count = serde_json::to_value(
            project_map_with_options(&count_store, "src", 2, 20, false).unwrap(),
        )
        .unwrap();
        assert_eq!(count["cycles"]["total"], (MAP_CYCLE_LIMIT + 1) as u32);
        assert_eq!(count["cycles"]["returned"], MAP_CYCLE_LIMIT as u32);
        assert_eq!(count["cycles"]["truncated"], true);
        assert_eq!(count["cycles"]["truncation_reason"], "cycle_limit");

        let member_path = tmp_db("project_map_cycle_membership_output_limit");
        let member_store = Store::open(&member_path).unwrap();
        let cycle_size = MAP_CYCLE_MEMBERSHIP_LIMIT + 1;
        let mut ids = Vec::with_capacity(cycle_size);
        let mut names = Vec::with_capacity(cycle_size);
        for index in 0..cycle_size {
            let file = format!("src/member{index:03}.rs");
            let name = format!("member_{index}");
            member_store.upsert_file(&file, 1, 1).unwrap();
            ids.push(
                member_store
                    .insert_symbol(&name, "module", &file, 1, 1, None, None)
                    .unwrap(),
            );
            names.push(name);
        }
        for index in 0..cycle_size {
            let next = (index + 1) % cycle_size;
            member_store
                .insert_edge(ids[index], Some(ids[next]), &names[next], "imports", 1)
                .unwrap();
        }
        let member = serde_json::to_value(
            project_map_with_options(&member_store, "src", 2, 20, false).unwrap(),
        )
        .unwrap();
        assert_eq!(member["cycles"]["total"], 1);
        assert_eq!(member["cycles"]["returned"], 0);
        assert_eq!(member["cycles"]["truncated"], true);
        assert_eq!(
            member["cycles"]["truncation_reason"],
            "cycle_membership_limit"
        );

        std::fs::remove_file(&count_path).ok();
        std::fs::remove_file(&member_path).ok();
    }

    #[test]
    fn project_map_is_stable_across_reverse_insert_and_vacuum() {
        fn build(path: &std::path::Path, reverse: bool) -> serde_json::Value {
            let store = Store::open(path).unwrap();
            let mut files = vec!["src/a.rs", "src/b.rs"];
            if reverse {
                files.reverse();
            }
            store.upsert_file("outside.rs", 1, 1).unwrap();
            let caller = store
                .insert_symbol("caller", "function", "outside.rs", 1, 2, None, None)
                .unwrap();
            for file in files {
                store.upsert_file(file, 1, 1).unwrap();
                let name = if file.ends_with("a.rs") {
                    "alpha"
                } else {
                    "beta"
                };
                let target = store
                    .insert_symbol(name, "function", file, 10, 12, None, None)
                    .unwrap();
                store
                    .insert_edge(caller, Some(target), name, "calls", 1)
                    .unwrap();
            }
            serde_json::to_value(project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap()
        }

        let first_path = tmp_db("project_map_stable_first");
        let second_path = tmp_db("project_map_stable_second");
        let first = build(&first_path, false);
        let second_before = build(&second_path, true);
        assert_eq!(first, second_before);
        rusqlite::Connection::open(&second_path)
            .unwrap()
            .execute_batch("VACUUM")
            .unwrap();
        let store = Store::open(&second_path).unwrap();
        let second_after =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap();
        assert_eq!(first, second_after);
        std::fs::remove_file(&first_path).ok();
        std::fs::remove_file(&second_path).ok();
    }

    #[test]
    fn project_map_exact_semantic_ties_ignore_insertion_ids_and_vacuum() {
        fn build(path: &std::path::Path, reverse: bool) -> Vec<u8> {
            let store = Store::open(path).unwrap();
            store.upsert_file("src/lib.rs", 1, 1).unwrap();
            store.upsert_file("outside.rs", 1, 1).unwrap();
            let mut variants = vec![
                ("function", Some("fn tied()")),
                ("method", Some("fn tied(&self)")),
            ];
            if reverse {
                variants.reverse();
            }
            let mut target = None;
            for (kind, signature) in variants {
                let id = store
                    .insert_symbol("tied", kind, "src/lib.rs", 10, 12, signature, None)
                    .unwrap();
                target.get_or_insert(id);
            }
            let caller = store
                .insert_symbol("caller", "function", "outside.rs", 1, 2, None, None)
                .unwrap();
            store
                .insert_edge(caller, target, "tied", "calls", 1)
                .unwrap();
            serde_json::to_vec(&project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap()
        }

        let first_path = tmp_db("project_map_semantic_ties_first");
        let second_path = tmp_db("project_map_semantic_ties_second");
        let first = build(&first_path, false);
        let second_before = build(&second_path, true);
        assert_eq!(first, second_before);
        rusqlite::Connection::open(&second_path)
            .unwrap()
            .execute_batch("VACUUM")
            .unwrap();
        let second_after = {
            let store = Store::open(&second_path).unwrap();
            serde_json::to_vec(&project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap()
        };
        assert_eq!(first, second_after);
        std::fs::remove_file(&first_path).ok();
        std::fs::remove_file(&second_path).ok();
    }

    #[test]
    fn project_map_large_out_of_scope_fixture_stays_within_fetch_caps() {
        let path = tmp_db("project_map_out_of_scope");
        let store = Store::open(&path).unwrap();
        store
            .seed_files(
                (0..100_000).map(|index| format!("vendor/f{index:06}.rs")),
                1,
            )
            .unwrap();
        store.upsert_file("src/a.rs", 1, 1).unwrap();
        store.upsert_file("src/b.rs", 1, 1).unwrap();

        let value =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap();
        assert_eq!(value["files"]["total"], 2);
        assert_eq!(value["files"]["returned"], 2);
        assert_eq!(value["files"]["truncated"], false);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_reports_component_top_limit() {
        let path = tmp_db("project_map_component_top_limit");
        let store = Store::open(&path).unwrap();
        for file in ["alpha/lib.rs", "beta/lib.rs", "gamma/lib.rs"] {
            store.upsert_file(file, 1, 1).unwrap();
        }

        let value =
            serde_json::to_value(project_map_with_options(&store, ".", 1, 1, false).unwrap())
                .unwrap();
        assert_eq!(value["components"]["returned"], 1);
        assert_eq!(value["components"]["truncated"], true);
        assert_eq!(value["components"]["truncation_reason"], "top_limit");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_dot_component_boundaries_exclude_nested_and_work_at_root() {
        let directory_path = tmp_db("project_map_dot_directory");
        let directory_store = Store::open(&directory_path).unwrap();
        for file in ["src/app/lib.rs", "src/app/nested/lib.rs", "outside.rs"] {
            directory_store.upsert_file(file, 1, 1).unwrap();
        }
        let direct_target = directory_store
            .insert_symbol(
                "direct_target",
                "function",
                "src/app/lib.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let nested_target = directory_store
            .insert_symbol(
                "nested_target",
                "function",
                "src/app/nested/lib.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let outside = directory_store
            .insert_symbol("outside", "function", "outside.rs", 1, 2, None, None)
            .unwrap();
        directory_store
            .insert_edge(outside, Some(direct_target), "direct_target", "calls", 1)
            .unwrap();
        directory_store
            .insert_edge(outside, Some(nested_target), "nested_target", "calls", 2)
            .unwrap();

        let directory = serde_json::to_value(
            project_map_with_options(&directory_store, "src/app", 1, 20, false).unwrap(),
        )
        .unwrap();
        let directory_components = directory["components"]["items"].as_array().unwrap();
        let dot = directory_components
            .iter()
            .find(|component| component["path"] == ".")
            .unwrap();
        let nested = directory_components
            .iter()
            .find(|component| component["path"] == "nested")
            .unwrap();
        assert_eq!(dot["boundaries"]["returned"], 1);
        assert_eq!(dot["boundaries"]["items"][0]["name"], "direct_target");
        assert_eq!(nested["boundaries"]["returned"], 1);
        assert_eq!(nested["boundaries"]["items"][0]["name"], "nested_target");

        let root_path = tmp_db("project_map_dot_root");
        let root_store = Store::open(&root_path).unwrap();
        for file in ["root.rs", "root_caller.rs", "pkg/lib.rs", "pkg/caller.rs"] {
            root_store.upsert_file(file, 1, 1).unwrap();
        }
        let root_target = root_store
            .insert_symbol("root_target", "function", "root.rs", 1, 2, None, None)
            .unwrap();
        let nested_target = root_store
            .insert_symbol("nested_target", "function", "pkg/lib.rs", 1, 2, None, None)
            .unwrap();
        let nested_caller = root_store
            .insert_symbol(
                "nested_caller",
                "function",
                "pkg/caller.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let root_caller = root_store
            .insert_symbol(
                "root_caller",
                "function",
                "root_caller.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        root_store
            .insert_edge(nested_caller, Some(root_target), "root_target", "calls", 1)
            .unwrap();
        root_store
            .insert_edge(
                root_caller,
                Some(nested_target),
                "nested_target",
                "calls",
                1,
            )
            .unwrap();

        let root =
            serde_json::to_value(project_map_with_options(&root_store, ".", 1, 20, false).unwrap())
                .unwrap();
        let root_components = root["components"]["items"].as_array().unwrap();
        let dot = root_components
            .iter()
            .find(|component| component["path"] == ".")
            .unwrap();
        let package = root_components
            .iter()
            .find(|component| component["path"] == "pkg")
            .unwrap();
        assert_eq!(dot["boundaries"]["returned"], 1);
        assert_eq!(dot["boundaries"]["items"][0]["name"], "root_target");
        assert_eq!(package["boundaries"]["returned"], 1);
        assert_eq!(package["boundaries"]["items"][0]["name"], "nested_target");
        std::fs::remove_file(&directory_path).ok();
        std::fs::remove_file(&root_path).ok();
    }

    #[test]
    fn project_map_boundary_exact_cap_is_not_truncated() {
        let path = tmp_db("project_map_boundary_exact_cap");
        let store = Store::open(&path).unwrap();
        store.upsert_file("src/lib.rs", 1, 1).unwrap();
        store.upsert_file("outside.rs", 1, 1).unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 2, None, None)
            .unwrap();
        for index in 0..MAP_BOUNDARY_LIMIT {
            let name = format!("target_{index:02}");
            let target = store
                .insert_symbol(
                    &name,
                    "function",
                    "src/lib.rs",
                    index as u32 + 1,
                    index as u32 + 1,
                    None,
                    None,
                )
                .unwrap();
            store
                .insert_edge(caller, Some(target), &name, "calls", index as u32 + 1)
                .unwrap();
        }

        let value =
            serde_json::to_value(project_map_with_options(&store, "src", 2, 20, false).unwrap())
                .unwrap();
        let boundaries = &value["components"]["items"][0]["boundaries"];
        assert_eq!(boundaries["total"], MAP_BOUNDARY_LIMIT as u32);
        assert_eq!(boundaries["returned"], MAP_BOUNDARY_LIMIT as u32);
        assert_eq!(boundaries["truncated"], false);
        assert!(boundaries.get("truncation_reason").is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_map_boundary_cap_plus_one_and_global_probe_are_truthful() {
        let cap_path = tmp_db("project_map_boundary_cap_plus_one");
        let cap_store = Store::open(&cap_path).unwrap();
        cap_store.upsert_file("src/lib.rs", 1, 1).unwrap();
        cap_store.upsert_file("outside.rs", 1, 1).unwrap();
        let cap_caller = cap_store
            .insert_symbol("caller", "function", "outside.rs", 1, 2, None, None)
            .unwrap();
        for index in 0..=MAP_BOUNDARY_LIMIT {
            let name = format!("target_{index:02}");
            let target = cap_store
                .insert_symbol(
                    &name,
                    "function",
                    "src/lib.rs",
                    index as u32 + 1,
                    index as u32 + 1,
                    None,
                    None,
                )
                .unwrap();
            cap_store
                .insert_edge(cap_caller, Some(target), &name, "calls", index as u32 + 1)
                .unwrap();
        }
        let cap = serde_json::to_value(
            project_map_with_options(&cap_store, "src", 2, 20, false).unwrap(),
        )
        .unwrap();
        let cap_boundaries = &cap["components"]["items"][0]["boundaries"];
        assert!(cap_boundaries["total"].is_null());
        assert_eq!(cap_boundaries["returned"], MAP_BOUNDARY_LIMIT as u32);
        assert_eq!(cap_boundaries["truncated"], true);
        assert_eq!(cap_boundaries["truncation_reason"], "top_probe");

        let global_path = tmp_db("project_map_boundary_global_probe");
        let global_store = Store::open(&global_path).unwrap();
        global_store.upsert_file("outside.rs", 1, 1).unwrap();
        let global_caller = global_store
            .insert_symbol("caller", "function", "outside.rs", 1, 2, None, None)
            .unwrap();
        for component in 0..MAP_COMPONENT_LIMIT {
            let file = format!("src/c{component:02}/lib.rs");
            global_store.upsert_file(&file, 1, 1).unwrap();
            for index in 0..=MAP_BOUNDARY_LIMIT {
                let name = format!("target_{component:02}_{index:02}");
                let target = global_store
                    .insert_symbol(
                        &name,
                        "function",
                        &file,
                        index as u32 + 1,
                        index as u32 + 1,
                        None,
                        None,
                    )
                    .unwrap();
                global_store
                    .insert_edge(
                        global_caller,
                        Some(target),
                        &name,
                        "calls",
                        index as u32 + 1,
                    )
                    .unwrap();
            }
        }
        let global = serde_json::to_value(
            project_map_with_options(&global_store, "src", 1, 20, false).unwrap(),
        )
        .unwrap();
        let components = global["components"]["items"].as_array().unwrap();
        let known_probe = components
            .iter()
            .find(|component| component["path"] == "c18")
            .unwrap();
        let global_probe = components
            .iter()
            .find(|component| component["path"] == "c19")
            .unwrap();
        assert_eq!(known_probe["boundaries"]["truncation_reason"], "top_probe");
        assert!(global_probe["boundaries"]["total"].is_null());
        assert_eq!(global_probe["boundaries"]["truncated"], true);
        assert_eq!(
            global_probe["boundaries"]["truncation_reason"],
            "global_probe_limit"
        );
        std::fs::remove_file(&cap_path).ok();
        std::fs::remove_file(&global_path).ok();
    }

    #[test]
    fn parse_duration_units() {
        assert_eq!(parse_duration("30s").unwrap(), 30);
        assert_eq!(parse_duration("10m").unwrap(), 600);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("1d").unwrap(), 86400);
        assert_eq!(parse_duration("0s").unwrap(), 0);
        assert_eq!(
            parse_duration("9223372036854775s").unwrap(),
            9_223_372_036_854_775
        );
        assert!(parse_duration("").is_err());
        assert!(parse_duration("h").is_err()); // too short to have a number
        assert!(parse_duration("5y").is_err()); // unknown suffix
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("é").is_err());
        assert!(parse_duration("1é").is_err());
        assert!(parse_duration("💥").is_err());
        assert!(parse_duration("9223372036854776s").is_err());
        assert!(parse_duration("18446744073709551615d").is_err());
    }

    #[test]
    fn files_response_reports_bounded_inventory() {
        let path = tmp_db("files_response_limit");
        let mut store = Store::open(&path).unwrap();
        for (file, language) in [
            ("src/a.rs", "rust"),
            ("src/b.rs", "rust"),
            ("src/c.py", "python"),
        ] {
            store
                .commit_file(crate::store::PendingFile {
                    path: file.to_string(),
                    mtime: 1,
                    content_sha256: format!("hash-{file}"),
                    language: language.to_string(),
                    symbols: vec![crate::store::PendingSymbol {
                        name: "<module>".to_string(),
                        kind: "module".to_string(),
                        line_start: 1,
                        line_end: 1,
                        signature: None,
                        parent_index: None,
                        decorators: None,
                    }],
                    edges: Vec::new(),
                })
                .unwrap();
        }

        let bounded = files(&store, Some("src/"), None, Some(2)).unwrap();
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.prefix.as_deref(), Some("src/"));
        assert_eq!(bounded.language, None);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert_eq!(
            bounded
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/a.rs", "src/b.rs"]
        );

        let rust = files(&store, Some("src/"), Some("rust"), Some(1)).unwrap();
        assert_eq!(rust.total, 2);
        assert_eq!(rust.count, 1);
        assert_eq!(rust.language.as_deref(), Some("rust"));
        assert!(rust.truncated);

        let complete = files(&store, None, None, None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn unreferenced_response_reports_exact_total_and_bounded_rows() {
        let path = tmp_db("unreferenced_response_limit");
        let store = Store::open(&path).unwrap();
        for (name, file) in [
            ("alpha", "src/a.rs"),
            ("beta", "src/b.rs"),
            ("gamma", "src/c.rs"),
        ] {
            store
                .insert_symbol(name, "function", file, 1, 2, None, None)
                .unwrap();
        }

        let bounded = unreferenced(&store, Some("function"), None, Some(2)).unwrap();
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert_eq!(
            bounded
                .symbols
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );

        let complete = unreferenced(&store, Some("function"), None, None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn api_surface_response_reports_exact_total_and_bounded_rows() {
        let path = tmp_db("api_surface_response_limit");
        let store = Store::open(&path).unwrap();
        let caller = store
            .insert_symbol("outside", "function", "src/main.rs", 1, 3, None, None)
            .unwrap();
        for (name, file) in [
            ("alpha", "src/api/a.rs"),
            ("beta", "src/api/b.rs"),
            ("gamma", "src/api/c.rs"),
        ] {
            let target = store
                .insert_symbol(name, "function", file, 1, 2, None, None)
                .unwrap();
            store
                .insert_edge(caller, Some(target), name, "calls", 2)
                .unwrap();
        }

        let bounded = api_surface(&store, "src/api/", None, Some(2)).unwrap();
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert!(bounded
            .symbols
            .iter()
            .all(|symbol| symbol.precision.is_some()));
        assert!(bounded
            .precision_notes
            .iter()
            .any(|note| note.contains("not_definition_resolved")));
        assert_eq!(
            bounded
                .symbols
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );

        let complete = api_surface(&store, "src/api/", None, None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn imported_by_response_reports_selector_precision_and_bounded_rows() {
        let path = tmp_db("imported_by_response_limit");
        let store = Store::open(&path).unwrap();
        for file in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            let module = store
                .insert_symbol("<module>", "module", file, 1, 1, None, None)
                .unwrap();
            store
                .insert_edge(module, None, "core", "imports", 1)
                .unwrap();
        }

        let bounded = imported_by(&store, "core", "name", None, Some(2)).unwrap();
        assert_eq!(bounded.name, "core");
        assert_eq!(bounded.query, "core");
        assert_eq!(bounded.match_kind, "name");
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert_eq!(
            bounded.files,
            vec![String::from("src/a.rs"), String::from("src/b.rs")]
        );
        assert!(bounded
            .precision_notes
            .iter()
            .any(|note| note == "leaf_name_matching_can_pool_unrelated_import_paths"));

        let complete = imported_by(&store, "core", "name", None, None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);

        let normalized = imported_by(&store, "core", "unsupported", None, Some(2)).unwrap();
        assert_eq!(normalized.match_kind, "name");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn callers_response_reports_exact_total_and_bounded_rows() {
        let path = tmp_db("callers_response_limit");
        let store = Store::open(&path).unwrap();
        let target = store
            .insert_symbol("target", "function", "src/target.rs", 1, 2, None, None)
            .unwrap();
        for (name, file) in [
            ("alpha", "src/a.rs"),
            ("beta", "src/b.rs"),
            ("gamma", "src/c.rs"),
        ] {
            let caller = store
                .insert_symbol(name, "function", file, 1, 2, None, None)
                .unwrap();
            store
                .insert_edge(caller, Some(target), "target", "calls", 2)
                .unwrap();
        }

        let bounded = callers(&store, "target", None, None, Some(2)).unwrap();
        assert_eq!(bounded.edge_kind, "calls");
        assert_eq!(bounded.language, None);
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert_eq!(
            bounded
                .callers
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );

        let complete = callers(&store, "target", None, None, None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn imports_response_reports_exact_total_and_bounded_rows() {
        let path = tmp_db("imports_response_limit");
        let store = Store::open(&path).unwrap();
        let module = store
            .insert_symbol("<module>", "module", "src/app.rs", 1, 1, None, None)
            .unwrap();
        for (name, line) in [("alpha", 1), ("beta", 2), ("gamma", 3)] {
            store
                .insert_edge(module, None, name, "imports", line)
                .unwrap();
        }

        let bounded = imports(&store, "src/app.rs", Some(2)).unwrap();
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert_eq!(
            bounded
                .imports
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
        assert!(bounded
            .precision_notes
            .iter()
            .any(|note| note == "dynamic_imports_and_runtime_loading_may_be_missing"));

        let complete = imports(&store, "src/app.rs", None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn symbols_in_file_response_reports_exact_total_and_bounded_rows() {
        let path = tmp_db("symbols_in_file_response_limit");
        let store = Store::open(&path).unwrap();
        for (name, line) in [("alpha", 1), ("beta", 2), ("gamma", 3)] {
            store
                .insert_symbol(name, "function", "src/app.rs", line, line, None, None)
                .unwrap();
        }

        let bounded = symbols_in_file(&store, "src/app.rs", Some(2)).unwrap();
        assert_eq!(bounded.total, 3);
        assert_eq!(bounded.count, 2);
        assert_eq!(bounded.row_limit, Some(2));
        assert!(bounded.truncated);
        assert_eq!(
            bounded
                .symbols
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
        assert!(bounded
            .precision_notes
            .iter()
            .any(|note| note == "symbols_are_syntactically_extracted_not_compiler_resolved"));

        let complete = symbols_in_file(&store, "src/app.rs", None).unwrap();
        assert_eq!(complete.total, 3);
        assert_eq!(complete.count, 3);
        assert_eq!(complete.row_limit, None);
        assert!(!complete.truncated);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn recent_changes_filters() {
        let path = tmp_db("recent_changes_filters");
        let store = Store::open(&path).unwrap();
        // indexer stores indexed_at in ms — match that convention
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        // file_a touched 30s ago, file_b 2h ago (ms)
        store.upsert_file("file_a.py", now_ms - 30_000, 5).unwrap();
        store
            .upsert_file("file_b.py", now_ms - 7_200_000, 3)
            .unwrap();
        store
            .upsert_file("future.py", now_ms + 3_600_000, 1)
            .unwrap();

        // "1h" window catches only file_a
        let recent = recent_changes(&store, "1h").unwrap();
        assert_eq!(recent.count, 1);
        assert_eq!(recent.files[0].path, "file_a.py");
        assert_eq!(recent.timestamp_basis, "stored_source_mtime");
        assert!(recent.window_start_unix_ms >= now_ms - 3_600_000);
        assert!(recent.as_of_unix_ms >= now_ms);

        // "3h" catches both
        let wider = recent_changes(&store, "3h").unwrap();
        assert_eq!(wider.count, 2);
        assert!(wider.files.iter().all(|file| file.path != "future.py"));

        let bounded = recent_changes_bounded(&store, "3h", 1).unwrap();
        assert_eq!(bounded.total, 2);
        assert_eq!(bounded.count, 1);
        assert!(bounded.truncated);
        assert_eq!(bounded.row_limit, Some(1));
        assert_eq!(bounded.files[0].path, "file_a.py");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dependency_cycle_bounds_never_return_partial_scc_membership() {
        let cycles = vec![
            vec!["a.rs".into(), "b.rs".into(), "c.rs".into()],
            vec!["d.rs".into(), "e.rs".into()],
            vec!["f.rs".into(), "g.rs".into()],
        ];
        let member_limited =
            format_dependency_cycles(None, 2, cycles.clone(), false, Some(10), Some(4));
        assert_eq!(member_limited.total, Some(3));
        assert_eq!(member_limited.total_members, Some(7));
        assert_eq!(member_limited.count, 1);
        assert_eq!(member_limited.returned_members, 3);
        assert_eq!(member_limited.cycles[0], cycles[0]);
        assert!(member_limited.truncated);
        assert_eq!(member_limited.truncation_reason, Some("member_limit"));

        let top_limited =
            format_dependency_cycles(Some("rust"), 2, cycles, false, Some(1), Some(100));
        assert_eq!(top_limited.language.as_deref(), Some("rust"));
        assert_eq!(top_limited.count, 1);
        assert_eq!(top_limited.truncation_reason, Some("top"));

        let graph_limited =
            format_dependency_cycles(None, 2, Vec::new(), true, Some(10), Some(100));
        assert_eq!(graph_limited.total, None);
        assert_eq!(graph_limited.total_members, None);
        assert_eq!(graph_limited.count, 0);
        assert!(graph_limited.graph_truncated);
        assert_eq!(graph_limited.truncation_reason, Some("graph_work_limit"));
        assert!(graph_limited
            .precision_notes
            .iter()
            .any(|note| note.starts_with("imports_resolve_by_leaf_name_within_one_language")));
    }

    #[test]
    fn mcp_symbol_diff_preserves_arrays_and_reports_collection_coverage() {
        let symbol = |index: u32| crate::diff::SymbolRef {
            file: format!("src/{index}.rs"),
            name: format!("symbol_{index}"),
            kind: "function".to_string(),
            line: index + 1,
            signature: None,
        };
        let mut diff = crate::diff::SymbolDiff {
            git_ref: "main".to_string(),
            files_in_diff: vec!["src/0.rs".into(), "src/1.rs".into(), "src/2.rs".into()],
            added: vec![symbol(0), symbol(1), symbol(2)],
            removed: vec![symbol(3)],
            signature_changed: Vec::new(),
            errors: vec!["a".into(), "b".into(), "c".into()],
            truncated: false,
        };

        let bounded = bounded_symbol_diff_response(diff.clone(), 2);
        assert_eq!(bounded.files_in_diff.len(), 2);
        assert_eq!(bounded.added.len(), 2);
        assert_eq!(bounded.removed.len(), 1);
        assert_eq!(bounded.errors.len(), 2);
        assert!(bounded.truncated);
        assert_eq!(bounded.truncation_reason, Some("top"));
        assert_eq!(bounded.coverage.added.total, Some(3));
        assert_eq!(bounded.coverage.added.observed_total, 3);
        assert_eq!(bounded.coverage.added.returned, 2);
        assert_eq!(bounded.coverage.removed.total, Some(1));
        assert!(!bounded.coverage.removed.truncated);

        diff.truncated = true;
        let source_limited = bounded_symbol_diff_response(diff, SYMBOL_DIFF_MAX_TOP);
        assert_eq!(source_limited.coverage.added.total, None);
        assert_eq!(source_limited.coverage.added.observed_total, 3);
        assert!(source_limited.coverage.added.truncated);
        assert_eq!(
            source_limited.coverage.added.truncation_reason,
            Some("source_file_limit")
        );
        assert_eq!(source_limited.truncation_reason, Some("source_file_limit"));
    }

    #[test]
    fn outline_tree() {
        let path = tmp_db("outline_tree");
        let store = Store::open(&path).unwrap();
        // Class Foo (line 1) with methods bar (5) and baz (10).
        let foo = store
            .insert_symbol("Foo", "class", "x.py", 1, 15, None, None)
            .unwrap();
        let _bar = store
            .insert_symbol(
                "bar",
                "method",
                "x.py",
                5,
                7,
                Some("def bar(self)"),
                Some(foo),
            )
            .unwrap();
        let _baz = store
            .insert_symbol(
                "baz",
                "method",
                "x.py",
                10,
                12,
                Some("def baz(self)"),
                Some(foo),
            )
            .unwrap();
        // Sibling top-level function (line 20).
        let _helper = store
            .insert_symbol("helper", "function", "x.py", 20, 22, None, None)
            .unwrap();

        let out = outline(&store, "x.py").unwrap();
        assert_eq!(out.count, 4);
        assert_eq!(out.nodes.len(), 2); // Foo + helper

        // Nodes ordered by line_start
        assert_eq!(out.nodes[0].name, "Foo");
        assert_eq!(out.nodes[0].children.len(), 2);
        assert_eq!(out.nodes[0].children[0].name, "bar");
        assert_eq!(out.nodes[0].children[1].name, "baz");

        assert_eq!(out.nodes[1].name, "helper");
        assert!(out.nodes[1].children.is_empty());

        let bounded = outline_bounded(&store, "x.py", 3).unwrap();
        assert_eq!(bounded.total, 4);
        assert_eq!(bounded.count, 3);
        assert!(bounded.truncated);
        assert_eq!(bounded.truncation_reason, Some("top"));
        assert_eq!(bounded.row_limit, Some(3));
        assert_eq!(bounded.nodes.len(), 1);
        assert_eq!(bounded.nodes[0].name, "Foo");
        assert_eq!(bounded.nodes[0].children.len(), 2);
        assert!(!bounded.depth_limited);

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn bounded_outline_discloses_depth_cutoff() {
        let path = tmp_db("bounded_outline_depth");
        let store = Store::open(&path).unwrap();
        let mut parent = None;
        for depth in 0..=OUTLINE_MAX_DEPTH + 1 {
            parent = Some(
                store
                    .insert_symbol(
                        &format!("level_{depth}"),
                        "module",
                        "deep.rs",
                        depth + 1,
                        OUTLINE_MAX_DEPTH + 2,
                        None,
                        parent,
                    )
                    .unwrap(),
            );
        }

        let response = outline_bounded(&store, "deep.rs", OUTLINE_MAX_TOP).unwrap();
        assert_eq!(response.total, OUTLINE_MAX_DEPTH + 2);
        assert_eq!(response.count, OUTLINE_MAX_DEPTH + 1);
        assert!(response.truncated);
        assert!(response.depth_limited);
        assert_eq!(response.truncation_reason, Some("depth_limit"));
        assert_eq!(response.tree_depth_limit, Some(OUTLINE_MAX_DEPTH));
        assert!(response
            .precision_notes
            .iter()
            .any(|note| note == "descendants_beyond_tree_depth_limit_are_omitted"));

        std::fs::remove_file(path).ok();
    }

    fn mk_sym(name: &str, kind: &str, file: &str, line: u32, decorators: Option<&str>) -> Symbol {
        Symbol {
            id: 0,
            name: name.to_string(),
            kind: kind.to_string(),
            file_path: file.to_string(),
            line_start: line,
            line_end: line,
            signature: None,
            parent_id: None,
            decorators: decorators.map(String::from),
        }
    }

    #[test]
    fn collapse_partials_groups_only_partial_rows() {
        let mut symbols = vec![
            mk_sym("User", "class", "User.B.cs", 3, Some(",partial,")),
            mk_sym("User", "class", "User.A.cs", 3, Some(",partial,")),
            mk_sym("User", "class", "User.C.cs", 3, Some(",partial,")),
            mk_sym("Service", "class", "Service.cs", 2, None),
        ];
        for (index, symbol) in symbols.iter_mut().enumerate() {
            symbol.id = index as i64 + 1;
        }
        let namespaces = HashMap::from([
            (1, "App.Users".to_string()),
            (2, "App.Users".to_string()),
            (3, "App.Users".to_string()),
        ]);
        let hits = collapse_partial_hits(symbols, &namespaces);
        // 1 partial group (User) + 1 passthrough (Service) = 2
        assert_eq!(hits.len(), 2);

        let user = hits.iter().find(|h| h.name == "User").unwrap();
        // Canonical = lex-first file
        assert_eq!(user.file, "User.A.cs");
        let locs = user.locations.as_ref().expect("partial has locations");
        assert_eq!(locs.len(), 3);
        assert_eq!(locs[0].file, "User.A.cs");
        assert_eq!(locs[1].file, "User.B.cs");
        assert_eq!(locs[2].file, "User.C.cs");

        let service = hits.iter().find(|h| h.name == "Service").unwrap();
        assert!(service.locations.is_none());
    }

    #[test]
    fn bounded_search_reports_exact_raw_total_without_partial_grouping() {
        let path = tmp_db("bounded_search_raw_total");
        let store = Store::open(&path).unwrap();
        for file in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            store
                .insert_symbol("shared", "function", file, 1, 2, None, None)
                .unwrap();
        }

        let response = search_bounded(&store, "shared", None, None, false, 2).unwrap();
        assert_eq!(response.total, Some(3));
        assert_eq!(response.count, 2);
        assert!(response.truncated);
        assert_eq!(response.truncation_reason, Some("top"));
        assert_eq!(response.row_limit, Some(2));
        assert_eq!(response.raw_work_limit, None);
        assert_eq!(response.raw_candidate_total, 3);
        assert_eq!(response.raw_candidates_examined, 2);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn bounded_partial_search_marks_group_total_unknown_at_work_cap() {
        let path = tmp_db("bounded_search_work_limit");
        let store = Store::open(&path).unwrap();
        for index in 0..=SEARCH_RAW_WORK_LIMIT {
            store
                .insert_symbol(
                    "shared",
                    "function",
                    &format!("src/{index:04}.rs"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
        }

        let response = search_bounded(&store, "shared", None, None, true, 10).unwrap();
        assert_eq!(response.total, None);
        assert_eq!(response.count, 10);
        assert!(response.truncated);
        assert_eq!(response.truncation_reason, Some("raw_work_limit"));
        assert_eq!(response.raw_work_limit, Some(SEARCH_RAW_WORK_LIMIT));
        assert_eq!(response.raw_candidate_total, SEARCH_RAW_WORK_LIMIT + 1);
        assert_eq!(response.raw_candidates_examined, SEARCH_RAW_WORK_LIMIT);
        assert!(response.precision_notes.iter().any(|note| {
            note == "partial_type_groups_and_location_lists_may_be_incomplete_after_raw_work_limit"
        }));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn collapse_partials_passes_non_partial_duplicates_unchanged() {
        // Two distinct non-partial `Foo` classes in different namespaces — NOT a
        // partial collapse target, must remain separate hits.
        let symbols = vec![
            mk_sym("Foo", "class", "A/Foo.cs", 1, None),
            mk_sym("Foo", "class", "B/Foo.cs", 1, None),
        ];
        let hits = collapse_partial_hits(symbols, &HashMap::new());
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.locations.is_none()));
    }

    #[test]
    fn collapse_partials_does_not_merge_rows_without_shared_namespace_identity() {
        let symbols = vec![
            mk_sym(
                "Settings",
                "class",
                "AppA/Settings.cs",
                1,
                Some(",partial,"),
            ),
            mk_sym(
                "Settings",
                "class",
                "AppB/Settings.cs",
                1,
                Some(",partial,"),
            ),
        ];
        let hits = collapse_partial_hits(symbols, &HashMap::new());
        assert_eq!(hits.len(), 2);
        assert!(hits
            .iter()
            .all(|hit| hit.locations.as_ref().is_some_and(|rows| rows.len() == 1)));
    }

    #[test]
    fn search_collapses_partial_types_only_within_the_same_namespace() {
        let path = tmp_db("partial_namespace_identity");
        let mut store = Store::open(&path).unwrap();
        for (file, namespace) in [
            ("AppA/One.cs", "AppA"),
            ("AppA/Two.cs", "AppA"),
            ("AppB/One.cs", "AppB"),
        ] {
            store
                .commit_file(crate::store::PendingFile {
                    path: file.to_string(),
                    mtime: 1,
                    content_sha256: format!("hash-{file}"),
                    language: "csharp".to_string(),
                    symbols: vec![
                        crate::store::PendingSymbol {
                            name: "<module>".to_string(),
                            kind: "module".to_string(),
                            line_start: 1,
                            line_end: 3,
                            signature: None,
                            parent_index: None,
                            decorators: None,
                        },
                        crate::store::PendingSymbol {
                            name: namespace.to_string(),
                            kind: "namespace".to_string(),
                            line_start: 1,
                            line_end: 3,
                            signature: Some(format!("namespace {namespace}")),
                            parent_index: Some(0),
                            decorators: None,
                        },
                        crate::store::PendingSymbol {
                            name: "Settings".to_string(),
                            kind: "class".to_string(),
                            line_start: 2,
                            line_end: 3,
                            signature: Some("partial class Settings".to_string()),
                            parent_index: Some(1),
                            decorators: Some(",partial,".to_string()),
                        },
                    ],
                    edges: Vec::new(),
                })
                .unwrap();
        }

        let response = search(&store, "Settings", Some("class"), Some("csharp"), true).unwrap();
        assert_eq!(response.results.len(), 2);
        let location_counts: Vec<usize> = response
            .results
            .iter()
            .map(|hit| hit.locations.as_ref().unwrap().len())
            .collect();
        assert_eq!(location_counts, vec![2, 1]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn search_uses_the_full_nested_namespace_identity_for_partials() {
        let path = tmp_db("partial_nested_namespace_identity");
        let mut store = Store::open(&path).unwrap();
        for (file, outer) in [
            ("AppA/One.cs", "AppA"),
            ("AppA/Two.cs", "AppA"),
            ("AppB/One.cs", "AppB"),
        ] {
            store
                .commit_file(crate::store::PendingFile {
                    path: file.to_string(),
                    mtime: 1,
                    content_sha256: format!("hash-{file}"),
                    language: "csharp".to_string(),
                    symbols: vec![
                        crate::store::PendingSymbol {
                            name: "<module>".to_string(),
                            kind: "module".to_string(),
                            line_start: 1,
                            line_end: 5,
                            signature: None,
                            parent_index: None,
                            decorators: None,
                        },
                        crate::store::PendingSymbol {
                            name: outer.to_string(),
                            kind: "namespace".to_string(),
                            line_start: 1,
                            line_end: 5,
                            signature: Some(format!("namespace {outer}")),
                            parent_index: Some(0),
                            decorators: None,
                        },
                        crate::store::PendingSymbol {
                            name: "Common".to_string(),
                            kind: "namespace".to_string(),
                            line_start: 2,
                            line_end: 5,
                            signature: Some("namespace Common".to_string()),
                            parent_index: Some(1),
                            decorators: None,
                        },
                        crate::store::PendingSymbol {
                            name: "Settings".to_string(),
                            kind: "class".to_string(),
                            line_start: 3,
                            line_end: 4,
                            signature: Some("partial class Settings".to_string()),
                            parent_index: Some(2),
                            decorators: Some(",partial,".to_string()),
                        },
                    ],
                    edges: Vec::new(),
                })
                .unwrap();
        }

        let response = search(&store, "Settings", Some("class"), Some("csharp"), true).unwrap();
        assert_eq!(response.results.len(), 2);
        let location_counts = response
            .results
            .iter()
            .map(|hit| hit.locations.as_ref().unwrap().len())
            .collect::<Vec<_>>();
        assert_eq!(location_counts, vec![2, 1]);
        std::fs::remove_file(path).ok();
    }

    fn impact_repo(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = env::temp_dir().join(format!("mmcg-impact-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q", "--initial-branch=main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        for (path, content) in files {
            let target = dir.join(path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(target, content).unwrap();
        }
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "baseline"]);
        dir
    }

    fn write_impact_file(root: &Path, path: &str, content: &str) {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(target, content).unwrap();
    }

    fn index_impact(root: &Path, name: &str) -> Store {
        let db = env::temp_dir().join(format!("mmcg-impact-db-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let mut store = Store::open(db).unwrap();
        crate::indexer::Indexer::new(root)
            .index_all(&mut store, true)
            .unwrap();
        store
    }

    fn brief_repo(name: &str) -> (PathBuf, Store) {
        let escaped_source_path = if cfg!(windows) {
            "src/é quoted.py"
        } else {
            "src/é\"quoted.py"
        };
        let root = impact_repo(
            name,
            &[
                (
                    "src/app.py",
                    "def target():\n    return 1\n\ndef caller():\n    return target()\n",
                ),
                (
                    "src/test_app.py",
                    "from src.app import target\n\ndef test_target():\n    assert target() == 1\n",
                ),
                (
                    "api/consumer.py",
                    "from src.app import target\n\ndef boundary():\n    return target()\n",
                ),
                (escaped_source_path, "def unicode_target():\n    return 1\n"),
                (
                    "CONTEXT.md",
                    "# Target decision\nDO_NOT_OUTPUT_HISTORY_BODY target caller details.\n",
                ),
            ],
        );
        write_impact_file(
            &root,
            "src/app.py",
            "def target():\n    return 2\n\ndef caller():\n    return target()\n",
        );
        write_impact_file(
            &root,
            escaped_source_path,
            "def unicode_target():\n    return 2\n",
        );
        let store = index_impact(&root, name);
        (root, store)
    }

    #[test]
    fn brief_schema_v1_is_deterministic_bounded_and_body_free() {
        let (root, store) = brief_repo("brief_schema");
        let first = brief(
            &store,
            &root,
            "HEAD",
            BriefRole::Executor,
            8_000,
            &crate::mcp::brief_current_envelope_bytes,
        )
        .unwrap();
        let second = brief(
            &store,
            &root,
            "HEAD",
            BriefRole::Executor,
            8_000,
            &crate::mcp::brief_current_envelope_bytes,
        )
        .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.schema_version, 1);
        assert!(first.repository_content_untrusted);
        assert_eq!(first.freshness.structural.status, "fresh");
        assert!(matches!(
            first.freshness.history.status.as_str(),
            "fresh" | "incomplete"
        ));
        assert!(first
            .changes
            .symbols
            .items
            .iter()
            .any(|symbol| symbol.name == "target"));
        let caller = first
            .callers
            .items
            .iter()
            .find(|caller| caller.name == "caller")
            .expect("brief should retain the impacted caller");
        assert_eq!(caller.name_collision_count, 1);
        assert!(caller
            .edge_precision
            .iter()
            .any(|precision| precision == "medium:heuristic"));
        assert_eq!(caller.seed_total, 1);
        assert!(!caller.seeds_truncated);
        assert_eq!(caller.seeds.len(), 1);
        assert_eq!(caller.seeds[0].name, "target");
        let crossing = first
            .api_crossings
            .items
            .iter()
            .find(|crossing| crossing.impacted.name == "boundary")
            .expect("brief should retain the component crossing");
        assert_eq!(crossing.seed.name, "target");
        assert_eq!(crossing.changed_component, "src");
        assert_eq!(crossing.impacted_component, "api");
        let test = first
            .tests
            .items
            .iter()
            .find(|test| test.name == "test_target")
            .expect("brief should retain the candidate test");
        assert_eq!(test.evidence_total, 2);
        assert!(!test.evidence_truncated);
        assert!(test.evidence.iter().any(|evidence| {
            evidence.kind == "graph_seed"
                && evidence
                    .seed
                    .as_ref()
                    .is_some_and(|seed| seed.name == "target")
        }));
        assert!(test
            .evidence
            .iter()
            .any(|evidence| evidence.kind == "same_component_test_filename"));
        assert!(first
            .history
            .query_terms
            .iter()
            .any(|term| term == "target"));
        assert!(first.citations.items.iter().any(|citation| {
            citation
                .matched_terms
                .iter()
                .any(|term| term.eq_ignore_ascii_case("target"))
        }));
        let bytes = crate::mcp::brief_current_envelope_bytes(&first).unwrap();
        assert_eq!(first.budget.final_envelope_bytes, bytes as u32);
        assert_eq!(first.budget.estimated_tokens, bytes.div_ceil(4) as u32);
        assert!(first.budget.estimated_tokens <= first.budget.requested_tokens);
        let encoded = serde_json::to_string(&first).unwrap();
        assert!(encoded.contains("é"));
        assert!(encoded.contains("quoted.py"));
        assert!(!encoded.contains("DO_NOT_OUTPUT_HISTORY_BODY"));
        assert!(!encoded.contains("excerpt"));
        assert!(!encoded.contains("signature"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn brief_keeps_both_change_prefixes_when_one_row_of_each_fits() {
        let (root, store) = brief_repo("brief-change-prefixes");
        let size = |packet: &BriefPacket| {
            let rows = packet.changes.files.items.len() + packet.changes.symbols.items.len();
            Ok(4 * (1_000 + rows))
        };
        let full = brief(&store, &root, "HEAD", BriefRole::Planner, 8_000, &size).unwrap();
        assert_eq!(full.changes.files.returned, 2);
        assert_eq!(full.changes.symbols.returned, 2);
        for (budget, files, symbols) in [(1_002, 1, 1), (1_001, 1, 0), (1_000, 0, 0)] {
            let result = brief(&store, &root, "HEAD", BriefRole::Planner, budget, &size).unwrap();
            assert_eq!(
                result.changes.files.items,
                full.changes.files.items[..files]
            );
            assert_eq!(
                result.changes.symbols.items,
                full.changes.symbols.items[..symbols]
            );
            assert_eq!(result.omitted.changed_files.budget, 2 - files as u32);
            assert_eq!(result.omitted.changed_symbols.budget, 2 - symbols as u32);
            assert_eq!(result.budget.estimated_tokens, budget);
        }
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn brief_role_changes_prefix_admission_without_changing_schema() {
        let (root, store) = brief_repo("brief-role-admission");
        let mut full = brief(
            &store,
            &root,
            "HEAD",
            BriefRole::Executor,
            8_000,
            &crate::mcp::brief_current_envelope_bytes,
        )
        .unwrap();
        for index in 0..4 {
            full.tests.items.push(BriefTest {
                file: format!("src/test_{index}.py"),
                name: format!("test_{index}"),
                kind: "function".into(),
                line: index + 1,
                classification: "direct".into(),
                minimum_depth: Some(1),
                confidence: "high".into(),
                evidence_total: 1,
                evidence_truncated: false,
                evidence: vec![BriefTestEvidence {
                    kind: "graph_seed".into(),
                    seed: None,
                    component: None,
                }],
            });
            full.citations.items.push(BriefHistoryCitation {
                path: format!(".mastermind/tasks/{index}/spec.md"),
                kind: "task_spec".into(),
                matched_terms: vec!["target".into()],
                rank: index + 1,
            });
        }
        full.tests.total = Some(brief_u32(full.tests.items.len()));
        full.citations.total = Some(brief_u32(full.citations.items.len()));
        sync_brief_counts(&mut full);
        let size = &crate::mcp::brief_current_envelope_bytes;
        let full_size = |role| {
            let mut packet = full.clone();
            packet.role = role;
            stabilize_brief_budget(&mut packet, size).unwrap()
        };
        let budget = full_size(BriefRole::Planner).min(full_size(BriefRole::Executor)) - 1;
        let build = |role| {
            let mut packet = full.clone();
            packet.role = role;
            packet.budget.requested_tokens = budget;
            apply_brief_budget(packet, size).unwrap()
        };
        let planner = build(BriefRole::Planner);
        let executor = build(BriefRole::Executor);
        assert!(planner.tests.returned < executor.tests.returned);
        assert!(planner.citations.returned > executor.citations.returned);
        let planner = serde_json::to_value(planner).unwrap();
        let executor = serde_json::to_value(executor).unwrap();
        assert!(planner
            .as_object()
            .unwrap()
            .keys()
            .eq(executor.as_object().unwrap().keys()));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn brief_256_returns_a_precise_minimum_instead_of_overrunning() {
        let (root, store) = brief_repo("brief_minimum");
        let error = brief(
            &store,
            &root,
            "HEAD",
            BriefRole::Planner,
            256,
            &crate::mcp::brief_current_envelope_bytes,
        )
        .unwrap_err();
        match error {
            BriefError::BudgetTooSmall { minimum_tokens } => {
                assert!(minimum_tokens > 256);
                assert!(minimum_tokens <= BRIEF_MAX_BUDGET_TOKENS);
            }
            other => panic!("unexpected brief error: {other:?}"),
        }
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn brief_no_change_skips_fts_with_an_explicit_reason() {
        let root = impact_repo(
            "brief_no_change",
            &[("src/app.py", "def stable():\n    return 1\n")],
        );
        let store = index_impact(&root, "brief_no_change");
        let packet = brief(
            &store,
            &root,
            "HEAD",
            BriefRole::Auditor,
            8_000,
            &crate::mcp::brief_current_envelope_bytes,
        )
        .unwrap();
        assert!(!packet.history.query_performed);
        assert_eq!(
            packet.history.empty_reason.as_deref(),
            Some("no_eligible_changed_terms")
        );
        assert!(packet.history.query_terms.is_empty());
        assert!(packet.citations.items.is_empty());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn brief_rejects_structural_and_history_snapshot_races() {
        for history_race in [false, true] {
            let suffix = if history_race { "history" } else { "worktree" };
            let (root, store) = brief_repo(&format!("brief-race-{suffix}"));
            let changed_root = root.clone();
            let _hook = install_brief_test_hook(move || {
                if history_race {
                    write_impact_file(
                        &changed_root,
                        "CONTEXT.md",
                        "# Replaced while briefing\nnew target record\n",
                    );
                } else {
                    write_impact_file(
                        &changed_root,
                        "src/app.py",
                        "def target():\n    return 3\n\ndef caller():\n    return target()\n",
                    );
                }
            });
            assert_eq!(
                brief(
                    &store,
                    &root,
                    "HEAD",
                    BriefRole::Auditor,
                    8_000,
                    &crate::mcp::brief_current_envelope_bytes,
                )
                .unwrap_err(),
                BriefError::SnapshotChanged
            );
            std::fs::remove_dir_all(root).ok();
        }
    }

    #[test]
    fn brief_history_terms_are_quoted_bounded_and_stable() {
        let changes = ImpactChanges {
            files: Collection {
                total: Some(2),
                returned: 2,
                truncated: false,
                truncation_reason: None,
                items: vec![
                    ChangedFile {
                        path: "src/HTTP-client.ts".into(),
                        status: "modified".into(),
                    },
                    ChangedFile {
                        path: "tests/ignored.py".into(),
                        status: "modified".into(),
                    },
                ],
            },
            symbols: Collection {
                total: Some(2),
                returned: 2,
                truncated: false,
                truncation_reason: None,
                items: vec![
                    ChangedSymbol {
                        file: "z.py".into(),
                        name: "Beta_handler".into(),
                        kind: "function".into(),
                        line: 9,
                        change: "body_changed".into(),
                    },
                    ChangedSymbol {
                        file: "a.py".into(),
                        name: "Alpha-handler".into(),
                        kind: "function".into(),
                        line: 1,
                        change: "body_changed".into(),
                    },
                ],
            },
        };
        let terms = brief_history_terms(&changes);
        assert_eq!(
            terms,
            vec![
                "alpha",
                "handler",
                "beta_handler",
                "http",
                "client",
                "ignored"
            ]
        );
        assert_eq!(
            brief_history_query(&terms),
            r#""alpha" OR "handler" OR "beta_handler" OR "http" OR "client" OR "ignored""#
        );
        assert!(terms.len() <= BRIEF_HISTORY_TERM_LIMIT);
    }

    #[test]
    fn brief_history_scope_reports_partial_changed_inputs() {
        let complete_files = Collection {
            total: Some(1),
            returned: 1,
            truncated: false,
            truncation_reason: None,
            items: vec![ChangedFile {
                path: "src/app.py".into(),
                status: "modified".into(),
            }],
        };
        let complete_symbols = Collection {
            total: Some(1),
            returned: 1,
            truncated: false,
            truncation_reason: None,
            items: vec![ChangedSymbol {
                file: "src/app.py".into(),
                name: "current".into(),
                kind: "function".into(),
                line: 1,
                change: "body_changed".into(),
            }],
        };
        assert!(!brief_history_terms_scope_incomplete(&ImpactChanges {
            files: complete_files.clone(),
            symbols: complete_symbols.clone(),
        }));
        assert!(brief_history_terms_scope_incomplete(&ImpactChanges {
            files: Collection {
                total: None,
                returned: 1,
                truncated: true,
                truncation_reason: Some("file_limit".into()),
                items: complete_files.items.clone(),
            },
            symbols: complete_symbols.clone(),
        }));
        assert!(brief_history_terms_scope_incomplete(&ImpactChanges {
            files: complete_files,
            symbols: Collection {
                total: None,
                returned: 1,
                truncated: true,
                truncation_reason: Some("symbol_limit".into()),
                items: complete_symbols.items,
            },
        }));
    }

    #[test]
    fn brief_sanitizer_escapes_controls_and_rejects_control_only_values() {
        assert_eq!(
            safe_brief_string("src/ok\n\u{202e}.rs").as_deref(),
            Some("src/ok\\u{000A}\\u{202E}.rs")
        );
        assert_eq!(safe_brief_string("\n\u{202e}"), None);
        let long = safe_brief_string(&"é".repeat(600)).unwrap();
        assert!(long.len() <= BRIEF_REPOSITORY_STRING_BYTES);
        assert!(long.ends_with("..."));
        let escape_boundary = safe_brief_string(&("a".repeat(504) + "\u{202e}" + "z")).unwrap();
        assert_eq!(escape_boundary, "a".repeat(504) + "...");
        assert!(!escape_boundary.contains("\\u{"));
        let (collection, omitted) = safe_brief_collection(
            [None, Some("safe")],
            BriefSourceLimit {
                total: Some(9),
                omitted: 7,
                exact: true,
            },
        );
        assert_eq!(collection.total, Some(9));
        assert_eq!(collection.returned, 1);
        assert_eq!(omitted.source_limit, 7);
        assert!(omitted.source_limit_exact);
        assert_eq!(omitted.unsafe_content, 1);
        assert_eq!(omitted.budget, 0);
    }

    #[test]
    fn brief_disciplines_keep_routing_counts_without_exposing_path_samples() {
        let disciplines = brief_disciplines(
            &ImpactDisciplines {
                detected: vec![
                    DisciplineSignal {
                        name: "frontend".into(),
                        basis: "component file type".into(),
                        file_count: 3,
                        files: vec!["web/source.tsx".into()],
                    },
                    DisciplineSignal {
                        name: "\u{202e}".into(),
                        basis: "unsafe".into(),
                        file_count: 1,
                        files: vec!["hidden.rs".into()],
                    },
                ],
                unclassified: vec!["internal/secret-name.rs".into()],
                unclassified_omitted: Some(2),
                note: "Repository-derived note is not a brief contract.".into(),
                scope_incomplete_reason: Some("file_limit".into()),
            },
            4,
        );

        assert_eq!(disciplines.change_impact_file_count, 4);
        assert_eq!(
            disciplines.detected,
            vec![BriefDisciplineSignal {
                name: "frontend".into(),
                basis: "component file type".into(),
                file_count: 3,
            }]
        );
        assert_eq!(disciplines.detected_unsafe_omitted, 1);
        assert_eq!(disciplines.unclassified_count, 3);
        assert_eq!(
            disciplines.scope_incomplete_reason.as_deref(),
            Some("file_limit")
        );
        let encoded = serde_json::to_string(&disciplines).unwrap();
        assert!(!encoded.contains("web/source.tsx"));
        assert!(!encoded.contains("internal/secret-name.rs"));
        assert!(!encoded.contains("Repository-derived note"));
        assert!(encoded.contains(BRIEF_DISCIPLINE_NOTE));
    }

    #[test]
    fn brief_unknown_source_truncation_stays_a_lower_bound() {
        let source = Collection {
            total: None,
            returned: 4,
            truncated: true,
            truncation_reason: Some("work_limit".into()),
            items: vec!["one", "two", "three", "four"],
        };
        let source_limit = brief_source_omitted(&source, 3);
        let (collection, omitted) =
            safe_brief_collection(source.items.into_iter().take(3).map(Some), source_limit);
        assert_eq!(collection.total, None);
        assert_eq!(collection.returned, 3);
        assert_eq!(omitted.source_limit, 2);
        assert!(!omitted.source_limit_exact);
    }

    #[test]
    fn brief_history_totals_use_exact_index_coverage_and_disclose_missing_sources() {
        let exact_at_cap = brief_history_source_limit(BRIEF_HISTORY_LIMIT as u32, 10, 0, false);
        assert_eq!(exact_at_cap.total, Some(BRIEF_HISTORY_LIMIT as u32));
        assert_eq!(exact_at_cap.omitted, 0);
        assert!(exact_at_cap.exact);

        for source_limit in [
            brief_history_source_limit(3, 3, 1, false),
            brief_history_source_limit(3, 3, 0, true),
        ] {
            assert_eq!(source_limit.total, None);
            assert_eq!(source_limit.omitted, 0);
            assert!(!source_limit.exact);
        }
        let bounded = brief_history_source_limit(12, 10, 0, false);
        assert_eq!(bounded.total, Some(12));
        assert_eq!(bounded.omitted, 2);
        assert!(bounded.exact);
    }

    #[test]
    fn brief_role_priority_is_fixed() {
        let names = |role| {
            brief_priority(role)
                .iter()
                .map(|section| match section {
                    BriefSection::Changes => "changes",
                    BriefSection::Engrams => "engrams",
                    BriefSection::ApiCrossings => "api_crossings",
                    BriefSection::Callers => "callers",
                    BriefSection::Tests => "tests",
                    BriefSection::History => "history",
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(BriefRole::Planner),
            [
                "changes",
                "engrams",
                "api_crossings",
                "callers",
                "history",
                "tests"
            ]
        );
        assert_eq!(
            names(BriefRole::Executor),
            ["changes", "api_crossings", "tests", "callers", "history"]
        );
        assert_eq!(
            names(BriefRole::Auditor),
            ["tests", "api_crossings", "callers", "changes", "history"]
        );
    }

    #[test]
    fn status_uses_bound_index_root_for_an_external_database() {
        let root = impact_repo(
            "status_external_db",
            &[("src/app.py", "def current():\n    return 1\n")],
        );
        let store = index_impact(&root, "status_external_db");
        assert!(!store.db_path().starts_with(&root));

        let response = crate::query_service::index_status(&store).unwrap();
        assert_eq!(response.db_path.as_deref(), store.db_path().to_str());
        assert_eq!(response.db_path_error, None);
        assert_eq!(response.stale_files, 0);
        assert!(!response.stale_files_truncated);
        assert_eq!(response.freshness_error, None);
        assert!(response.extractor_contract_current);
        assert!(response.concept_contract_current);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn status_marks_a_missing_index_root_as_unchecked() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("mmcg.db")).unwrap();

        let response = crate::query_service::index_status(&store).unwrap();
        assert_eq!(response.stale_files, 1);
        assert!(!response.stale_files_truncated);
        assert_eq!(response.freshness_error, Some("index_root_missing"));
        assert!(!response.concept_contract_current);
    }

    // APFS rejects invalid UTF-8 filenames before the status contract can
    // observe them. Linux accepts the exact native path used by SQLite.
    #[cfg(target_os = "linux")]
    #[test]
    fn status_does_not_publish_a_lossy_database_path() {
        use std::os::unix::ffi::OsStringExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory
            .path()
            .join(std::ffi::OsString::from_vec(b"mmcg-\xff.db".to_vec()));
        let store = Store::open(&path).unwrap();

        let response = crate::query_service::index_status(&store).unwrap();

        assert_eq!(response.db_path, None);
        assert_eq!(response.db_path_error, Some("non_utf8_path"));
        assert_eq!(response.freshness_error, Some("index_root_missing"));
        let json = serde_json::to_value(&response).unwrap();
        assert!(json["db_path"].is_null());
        assert_eq!(json["db_path_error"], "non_utf8_path");
    }

    #[test]
    fn change_impact_body_only_edit_seeds_callers() {
        let root = impact_repo(
            "body_edit",
            &[(
                "src/app.py",
                "def target():\n    return 1\n\ndef caller():\n    return target()\n",
            )],
        );
        write_impact_file(
            &root,
            "src/app.py",
            "def target():\n    return 2\n\ndef caller():\n    return target()\n",
        );
        let store = index_impact(&root, "body_edit");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert!(response
            .changes
            .symbols
            .items
            .iter()
            .any(|symbol| symbol.name == "target" && symbol.change == "body_changed"));
        assert!(response
            .impact
            .items
            .iter()
            .any(|impact| impact.symbol.name == "caller"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_returns_changed_test_at_depth_zero() {
        let root = impact_repo(
            "changed_test",
            &[(
                "tests/test_app.py",
                "def test_value():\n    assert 1 == 1\n",
            )],
        );
        write_impact_file(
            &root,
            "tests/test_app.py",
            "def test_value():\n    assert 2 == 2\n",
        );
        let store = index_impact(&root, "changed_test");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let candidate = response
            .tests
            .items
            .iter()
            .find(|test| test.symbol.name == "test_value")
            .unwrap();
        assert_eq!(candidate.classification, "direct");
        assert_eq!(candidate.minimum_depth, Some(0));
        assert_eq!(candidate.confidence, "high");
        assert!(candidate
            .evidence
            .iter()
            .any(|evidence| evidence.kind == "changed_test_symbol"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_binds_rust_library_calls_across_packages_and_hops() {
        let source = "fn value() -> u8 { 1 }\npub fn run() -> u8 { value() }\n";
        let root = impact_repo(
            "rust_library",
            &[
                (
                    "core/Cargo.toml",
                    "[package]\nname='task-core'\n[lib]\nname='api'\n",
                ),
                ("core/src/lib.rs", "pub mod task;\npub mod spec;\n"),
                ("core/src/task.rs", source),
                ("core/src/spec.rs", "pub fn run() -> u8 { 3 }\n"),
                (
                    "core/src/main.rs",
                    r#"fn main() {}
#[test]
fn binary() { api::task::run(); }
#[test]
fn unrelated_binary() { api::spec::run(); }
"#,
                ),
                (
                    "core/tests/suite.rs",
                    r#"use api::{task, spec as check};
#[cfg(unix)]
use api::task as selected;
#[cfg(not(unix))]
use api::spec as selected;
#[test]
fn conditional() { selected::run(); }
#[test]
fn imported() { task::run(); }
#[test]
fn unrelated_alias() { assert_eq!(check::run(), 3); }
#[test]
fn local_import() {
    use api::spec;
    spec::run();
}
#[test]
fn both() { check::run(); api::task::run(); }
"#,
                ),
                (
                    "app/Cargo.toml",
                    r#"[package]
name = "app"
[dependencies]
client = { package = "task-core", path = "../core" }
"#,
                ),
                ("app/src/main.rs", "fn main() {}\n"),
                (
                    "app/tests/consumer.rs",
                    r#"use client::task as job;
use client as service;
use client::spec::run;
#[test]
fn dependency() { job::run(); }
#[test]
fn unrelated_dependency() { client::spec::run(); }
#[test]
fn unrelated_crate_alias() { service::spec::run(); }
#[test]
fn unrelated_function() { run(); }
"#,
                ),
            ],
        );
        write_impact_file(&root, "core/src/task.rs", &source.replace('1', "2"));
        let store = index_impact(&root, "rust_library");
        let response = change_impact(&store, &root, "HEAD", 2, 100).unwrap();
        let linked: BTreeSet<_> = response
            .tests
            .items
            .iter()
            .filter_map(|test| {
                test.minimum_depth
                    .map(|depth| (test.symbol.name.as_str(), depth))
            })
            .collect();
        assert_eq!(
            linked,
            BTreeSet::from([
                ("binary", 2),
                ("conditional", 2),
                ("imported", 2),
                ("both", 2),
                ("dependency", 2)
            ])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_preserves_a_module_shadowing_the_library_name() {
        let suite = r#"mod api {
    pub mod task {
        pub fn run() -> u8 { 1 }
    }
}
#[test]
fn local() { assert_eq!(api::task::run(), 2); }
"#;
        let root = impact_repo(
            "shadowed_crate",
            &[
                ("Cargo.toml", "[package]\nname='api'\n"),
                ("src/lib.rs", "pub mod task { pub fn run() {} }\n"),
                ("tests/local.rs", suite),
                (
                    "tests/external.rs",
                    "#[test]\nfn external() { api::task::run(); }\n",
                ),
            ],
        );
        write_impact_file(&root, "tests/local.rs", &suite.replace('1', "2"));
        let store = index_impact(&root, "shadowed_crate");
        let response = change_impact(&store, &root, "HEAD", 1, 100).unwrap();
        let direct: Vec<_> = response
            .tests
            .items
            .iter()
            .filter(|test| test.minimum_depth == Some(1))
            .map(|test| test.symbol.name.as_str())
            .collect();
        assert_eq!(direct, ["local"]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_links_launched_cargo_commands_to_the_matching_handler() {
        let root = impact_repo(
            "rust_child_cli",
            &[
                (".gitignore", "Cargo.toml\n"),
                (
                    "src/lib.rs",
                    "pub fn emit() -> u8 { 1 }\npub fn inspect() -> u8 { 0 }\n",
                ),
                (
                    "src/main.rs",
                    r#"use clap::{Parser, Subcommand};
#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action {
    #[command(subcommand)]
    Bundle(Part),
    #[command(subcommand)]
    Other(Part),
}
#[derive(Subcommand)]
enum Part { WriteFile, Inspect }
fn main() {
    let cli = Cli::parse();
    match cli.action {
        Action::Bundle(Part::WriteFile) => { pack_lib::emit(); }
        Action::Bundle(Part::Inspect) => { pack_lib::inspect(); }
        Action::Other(part) => match part {
            Part::WriteFile => { pack_lib::emit(); }
            Part::Inspect => { pack_lib::inspect(); }
        }
    }
}
"#,
                ),
                (
                    "tests/launch.rs",
                    r#"use std::process::Command;
fn child(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_pack-tool"));
    cmd.args(args);
    cmd
}
fn launch(args: &[&str]) { child(args).output().unwrap(); }
fn success(args: &[&str], _: u8) -> bool { child(args).status().unwrap().success() }
struct Fixture;
impl Fixture {
    fn command(&self, args: &[&str]) -> Command { child(args) }
}
#[test]
fn asserted_helper() { assert!(success(&["bundle", "write-file"], 1)); }
#[test]
fn asserted_command() {
    let f = Fixture;
    assert!(f.command(&["bundle", "write-file"]).output().unwrap().status.success());
}
#[test]
fn asserted_builder() { assert!(child(&["bundle", "write-file"]).get_args().len() == 2); }
#[test]
fn asserted_shadow() {
    let success = |_: &[&str], _: u8| true;
    assert!(success(&["bundle", "write-file"], 1));
}
#[test]
fn assertion_message() { assert!(true, "{}", success(&["bundle", "write-file"], 1)); }
#[test]
fn asserted_sibling() { assert!(child(&["bundle", "inspect"]).status().unwrap().success()); }
#[test]
fn forwarded() { launch(&["bundle", "write-file"]); }
#[test]
fn sibling() { launch(&["bundle", "inspect", "write-file"]); }
#[test]
fn unresolved_sibling() { launch(&["other", "inspect"]); }
#[test]
fn wrong_executable() {
    Command::new("other").args(["bundle", "write-file"]).status().unwrap();
}
#[test]
fn different_binary() {
    Command::new(env!("CARGO_BIN_EXE_other")).args(["bundle", "write-file"]).output().unwrap();
}
#[test]
fn mention() {
    let _example = r"bundle write-file";
    let _binary = env!("CARGO_BIN_EXE_pack-tool");
}
#[test]
fn unused_builder() {
    let _cmd = child(&["bundle", "write-file"]);
    Command::new("echo").arg("bundle write-file").status().unwrap();
}
#[test]
fn shadowed_builder() {
    let mut cmd = Command::new("other");
    {
        let mut cmd = child(&["bundle"]);
        cmd.arg("write-file");
    }
    cmd.output().unwrap();
}
#[test]
fn cleared_args() {
    let mut args = vec!["bundle", "write-file"];
    args.clear();
    args.extend(["bundle", "inspect"]);
    launch(&args);
}
#[test]
fn overwritten_arg() {
    let mut args = ["bundle", "write-file"];
    args[1] = "inspect";
    launch(&args);
}
#[test]
fn configure_outer_builder() {
    let mut cmd = child(&["bundle"]);
    {
        cmd.arg("write-file");
        let mut cmd = Command::new("other");
        cmd.arg("inspect");
    }
    cmd.output().unwrap();
}
#[test]
fn ordinary_and_cli() {
    pack_lib::emit();
    child(&["bundle"]).arg("write-file").spawn().unwrap().wait().unwrap();
}
"#,
                ),
            ],
        );
        let manifest = "[package]\nname='pack-lib'\nautobins=false\n[[bin]]\nname='pack-tool'\npath='src/main.rs'\n";
        write_impact_file(&root, "Cargo.toml", manifest);
        write_impact_file(
            &root,
            "src/lib.rs",
            "pub fn emit() -> u8 { 2 }\npub fn inspect() -> u8 { 0 }\n",
        );
        let store = index_impact(&root, "rust_child_cli");
        let impact = || change_impact(&store, &root, "HEAD", 1, 100);
        let tests = impact().unwrap().tests;
        let linked: Vec<_> = tests
            .items
            .iter()
            .filter(|test| test.minimum_depth.is_some())
            .collect();
        assert_eq!(linked.len(), 5);
        for test in linked {
            assert_eq!(test.classification, "direct");
            assert_eq!(test.minimum_depth, Some(1));
            let evidence = serde_json::to_value(&test.evidence).unwrap();
            let dispatch = evidence
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["kind"] == "rust_cli_dispatch")
                .unwrap();
            assert_eq!(dispatch["dispatch"]["binary"], "pack-tool");
            assert_eq!(dispatch["dispatch"]["command"], "bundle write-file");
            assert_eq!(dispatch["dispatch"]["handler"]["file"], "src/lib.rs");
            assert_eq!(dispatch["dispatch"]["handler"]["name"], "emit");
            match test.symbol.name.as_str() {
                "ordinary_and_cli" => assert!(test.evidence.iter().any(|e| e.kind == "graph_seed")),
                "forwarded"
                | "configure_outer_builder"
                | "asserted_helper"
                | "asserted_command" => assert_eq!(test.evidence.len(), 1),
                other => panic!("unexpected command link to {other}"),
            }
        }
        let dependencies = (0..256)
            .map(|i| format!("dep{i}='1'\n"))
            .collect::<String>();
        write_impact_file(
            &root,
            "Cargo.toml",
            &format!("{manifest}[dependencies]\n{dependencies}"),
        );
        let limited = impact().unwrap();
        assert!(limited
            .precision_notes
            .iter()
            .any(|note| note == "rust_crate_binding_limit"));
        assert_eq!(
            serde_json::to_value(limited.tests.items).unwrap(),
            serde_json::to_value(tests.items).unwrap()
        );
        let path = root.join("Cargo.toml");
        let renamed = manifest.replace("pack-tool", "other-tool");
        let _hook =
            install_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck, move || {
                std::fs::write(path, renamed).unwrap();
            });
        assert_eq!(impact().unwrap_err(), ChangeImpactError::SnapshotChanged);
        assert!(impact()
            .unwrap()
            .tests
            .items
            .iter()
            .all(|test| test.symbol.name != "forwarded"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_binds_a_cli_method_to_its_imported_library_type() {
        let source = r#"pub struct Reader;
impl Reader {
    pub fn load() -> u8 { 1 }
}
pub struct Cache;
impl Cache { pub fn load() -> u8 { 3 } }
"#;
        let root = impact_repo(
            "cli_method_owner",
            &[
                ("Cargo.toml", "[package]\nname='tool'\n"),
                ("src/lib.rs", source),
                (
                    "src/main.rs",
                    r#"use clap::{Parser, Subcommand};
use tool::Reader;
use tool::Reader as Alias;
use tool::Cache;
#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    action: Action,
}
#[derive(Subcommand)]
enum Action { Read, Alias, Cached, Shadow, Conditional }
fn main() {
    let cli = Cli::parse();
    match cli.action {
        Action::Read => { Reader::load(); }
        Action::Alias => { Alias::load(); }
        Action::Cached => { Cache::load(); }
        Action::Shadow => {
            use tool::Cache as Reader;
            Reader::load();
        }
        Action::Conditional => {
            if std::env::var_os("ENABLED").is_some() { Reader::load(); }
        }
    }
}
"#,
                ),
                (
                    "tests/launch.rs",
                    r#"use std::process::Command;
fn launch(cmd: &str) { Command::new(env!("CARGO_BIN_EXE_tool")).arg(cmd).output().unwrap(); }
#[test]
fn read() { launch("read"); }
#[test]
fn alias() { launch("alias"); }
#[test]
fn cached() { launch("cached"); }
#[test]
fn shadow() { launch("shadow"); }
#[test]
fn conditional() { launch("conditional"); }
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/lib.rs", &source.replace("{ 1 }", "{ 2 }"));
        let store = index_impact(&root, "cli_method_owner");
        let tests = change_impact(&store, &root, "HEAD", 1, 100).unwrap().tests;
        let calls: Vec<_> = tests
            .items
            .iter()
            .flat_map(|test| {
                test.evidence.iter().filter_map(|edge| {
                    let call = edge.dispatch.as_ref()?;
                    Some((
                        test.symbol.name.as_str(),
                        call.command.as_str(),
                        call.handler.kind.as_str(),
                        call.handler.name.as_str(),
                        call.handler.line,
                        test.minimum_depth,
                    ))
                })
            })
            .collect();
        assert_eq!(
            calls,
            [
                ("read", "read", "method", "load", 3, Some(1)),
                ("alias", "alias", "method", "load", 3, Some(1)),
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_limits_a_forwarded_cli_edge_to_the_guarded_seed() {
        let baseline = r#"pub struct Config { pub publish: bool, pub dry_run: bool }
pub fn submit() -> u8 { 1 }
pub fn process(opts: Config) {
    if opts.publish && !opts.dry_run { submit(); }
}
"#;
        let root = impact_repo(
            "cli_guard",
            &[
                ("Cargo.toml", "[package]\nname='depot'\n"),
                ("src/lib.rs", baseline),
                (
                    "src/runner/mod.rs",
                    "mod publish;\npub use publish::go as route;\n",
                ),
                (
                    "src/runner/publish.rs",
                    "pub fn go(config: depot::Config) { depot::process(config); }\n",
                ),
                (
                    "src/main.rs",
                    r#"use clap::{Parser, Subcommand};
mod runner;
#[derive(Parser)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<String>,
    #[command(subcommand)]
    cmd: Action,
}
#[derive(Subcommand)]
enum Action { Send(Options) }
#[derive(clap::Args)]
struct Options {
    #[arg(long)]
    publish: bool,
    #[arg(long)]
    dry_run: bool,
}
fn main() {
    let cli = Cli::parse();
    match cli.cmd {
        Action::Send(Options { publish, dry_run }) => {
            runner::route(depot::Config { publish, dry_run });
        }
    }
}
"#,
                ),
                (
                    "tests/runner.rs",
                    r#"use std::process::{Command, Output};
struct Runner;
impl Runner {
    fn build(&self, executable: &str) -> Command { Command::new(executable) }
    fn start(&self, options: &[&str]) -> Output {
        let mut cmd = self.build(env!("CARGO_BIN_EXE_depot"));
        cmd.args(["--config", "config.txt", "send"]).args(options);
        cmd.output().unwrap()
    }
    fn live(&self) -> Output { self.start(&["--publish"]) }
}
fn check(run: impl Fn(&str)) { run("--publish"); }
fn ignore(_cb: impl Fn()) {}
#[test]
fn via_helper() { Runner.live(); }
#[test]
fn via_callback() { check(|flag| { let options = vec![flag]; Runner.start(&options); }); }
#[test]
fn in_assert() { assert!(Runner.live().status.success()); }
#[test]
fn unused() { ignore(|| { Runner.live(); }); }
#[test]
fn disabled() {
    let mut args = vec!["--publish"];
    args.push("--dry-run");
    Runner.start(&args);
}
#[test]
fn dry() { Runner.start(&["--publish", "--dry-run"]); }
#[test]
fn as_data() { Runner.start(&["--", "--publish"]); }
#[test]
fn no_flag() { Runner.start(&[]); }
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/lib.rs", &baseline.replace("{ 1 }", "{ 2 }"));
        let store = index_impact(&root, "cli_guard");
        let impact = |depth| change_impact(&store, &root, "HEAD", depth, 1).unwrap();
        assert!(impact(1).tests.items.is_empty());
        let response = impact(2);
        assert!(response.impact.truncated);
        assert_eq!(response.tests.total, Some(3));
        assert_eq!(
            response
                .tests
                .items
                .iter()
                .map(|t| t.symbol.name.as_str())
                .collect::<Vec<_>>(),
            ["via_helper", "via_callback", "in_assert"]
        );
        let linked = &response.tests.items[0];
        assert_eq!(linked.classification, "transitive");
        assert_eq!(linked.minimum_depth, Some(3));
        assert_eq!(linked.evidence[0].seed.as_ref().unwrap().name, "submit");
        let dispatch = linked.evidence[0].dispatch.as_ref().unwrap();
        assert_eq!(dispatch.handler.file, "src/runner/publish.rs");
        assert_eq!(dispatch.handler.name, "go");
        assert_eq!(dispatch.command, "send");
        let test_file = root.join("tests/runner.rs");
        let _hook =
            install_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck, move || {
                std::fs::write(test_file, "#[test] fn empty() {}").unwrap();
            });
        assert_eq!(
            change_impact(&store, &root, "HEAD", 2, 1).unwrap_err(),
            ChangeImpactError::SnapshotChanged
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    fn paged_test_impact(
        store: &Store,
        root: &Path,
        depth: u32,
        cursor: TestCursor<'_>,
    ) -> Result<(ChangeImpactResponse, Option<String>), ChangeImpactError> {
        change_impact_page(store, root, "HEAD", depth, 100, Some(cursor))
    }

    const SAVE_CLI: &str = r#"use clap::{Parser, Subcommand};
#[derive(Parser)]
struct Cli { #[command(subcommand)] cmd: Cmd }
#[derive(Subcommand)]
enum Cmd { Save }
fn main() {
    let cli = Cli::parse();
    match cli.cmd { Cmd::Save => { depot::save(); } }
}
"#;

    #[test]
    fn change_impact_reuses_cli_links_across_pages_only_on_matching_inputs() {
        let suite = (0..501)
            .map(|n| format!("#[test]\nfn smoke_{n}() {{ launch(); }}\n"))
            .collect::<String>();
        let suite = format!(
            r#"fn launch() {{
    std::process::Command::new(env!("CARGO_BIN_EXE_depot")).arg("save").status().unwrap();
}}
{suite}"#
        );
        let root = impact_repo(
            "cli_paging",
            &[
                (".gitignore", "Cargo.toml\n"),
                ("src/lib.rs", "pub fn save() -> u8 { 1 }\n"),
                ("src/main.rs", SAVE_CLI),
                ("tests/suite.rs", &suite),
                ("tests/other.rs", "#[test]\nfn unrelated() {}\n"),
            ],
        );
        write_impact_file(&root, "Cargo.toml", "[package]\nname='depot'\n");
        write_impact_file(&root, "src/lib.rs", "pub fn save() -> u8 { 2 }\n");
        let store = index_impact(&root, "cli_paging");
        let page = |cursor| paged_test_impact(&store, &root, 1, cursor);
        let before = rust_cli::PARSES.get();
        let (first, cursor) = page(TestCursor::default()).unwrap();
        assert_eq!(first.tests.total, Some(501));
        let cursor = cursor.unwrap();
        let cold = rust_cli::PARSES.get();
        assert!(cold > before);
        let (last, next) = page(TestCursor::parse(&cursor).unwrap()).unwrap();
        assert_eq!(rust_cli::PARSES.get(), cold);
        assert!(next.is_none());
        assert_eq!(last.tests.returned, 1);
        assert_eq!(last.tests.items[0].symbol.name, "smoke_500");
        assert_eq!(
            last.tests.items[0].evidence[0]
                .dispatch
                .as_ref()
                .unwrap()
                .command,
            "save"
        );
        write_impact_file(&root, "Cargo.toml", "[package]\nname='different'\n");
        assert_eq!(
            page(TestCursor::parse(&cursor).unwrap()).unwrap_err(),
            ChangeImpactError::SnapshotChanged
        );
        assert_eq!(page(TestCursor::default()).unwrap().0.tests.total, Some(0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_revalidates_cli_sources_and_both_index_writers() {
        let launch = r#"#[test]
fn invokes() {
    std::process::Command::new(env!("CARGO_BIN_EXE_depot")).arg("save").status().unwrap();
}
"#;
        let root = impact_repo(
            "cli_writes",
            &[
                ("Cargo.toml", "[package]\nname='depot'\n"),
                ("src/lib.rs", "pub fn save() -> u8 { 1 }\n"),
                ("src/main.rs", SAVE_CLI),
                ("tests/other.rs", "#[test]\nfn unrelated() {}\n"),
            ],
        );
        write_impact_file(&root, "src/lib.rs", "pub fn save() -> u8 { 2 }\n");
        let mut store = index_impact(&root, "cli_writes");
        let query = |store: &Store| change_impact(store, &root, "HEAD", 1, 100);
        assert_eq!(query(&store).unwrap().tests.total, Some(0));
        let cold = rust_cli::PARSES.get();
        let version = store.data_version().unwrap();
        store.set_meta("cli_write", "1").unwrap();
        assert_eq!(store.data_version().unwrap(), version);
        assert_eq!(query(&store).unwrap().tests.total, Some(0));
        assert!(rust_cli::PARSES.get() > cold);

        let warm = rust_cli::PARSES.get();
        let other = root.join("tests/other.rs");
        {
            let _hook =
                install_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck, move || {
                    std::fs::write(other, launch).unwrap();
                });
            assert_eq!(
                query(&store).unwrap_err(),
                ChangeImpactError::SnapshotChanged
            );
            assert_eq!(rust_cli::PARSES.get(), warm);
        }
        assert_eq!(query(&store).unwrap_err(), ChangeImpactError::IndexStale);
        crate::indexer::Indexer::new(&root)
            .index_all(&mut store, true)
            .unwrap();
        let response = query(&store).unwrap();
        assert_eq!(response.tests.total, Some(1));
        assert_eq!(response.tests.items[0].symbol.name, "invokes");
        let writer = rusqlite::Connection::open(store.db_path()).unwrap();
        assert_eq!(
            writer.execute(
                "UPDATE symbols SET decorators=NULL WHERE file_path='tests/other.rs' AND name='invokes'",
                [],
            ).unwrap(),
            1
        );
        assert_eq!(query(&store).unwrap().tests.total, Some(0));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_discloses_incomplete_cli_scan_without_a_cursor() {
        let mut files = vec![
            ("Cargo.toml", "[package]\nname='depot'\n"),
            ("src/lib.rs", "pub fn save() -> u8 { 1 }\n"),
            ("src/main.rs", SAVE_CLI),
        ];
        let suites: Vec<_> = (0..128).map(|i| format!("tests/suite{i}.rs")).collect();
        files.extend(
            suites
                .iter()
                .map(|name| (name.as_str(), "#[test]\nfn smoke() {}\n")),
        );
        let root = impact_repo("cli_limit", &files);
        write_impact_file(&root, "src/lib.rs", "pub fn save() -> u8 { 2 }\n");
        let store = index_impact(&root, "cli_limit");
        let (response, cursor) =
            paged_test_impact(&store, &root, 1, TestCursor::default()).unwrap();
        assert_eq!(response.tests.total, None);
        assert!(response
            .precision_notes
            .iter()
            .any(|n| n == "rust_cli_work_limit"));
        assert_eq!(response.affected_components.total, None);
        assert!(response.impact.total.is_some());
        assert!(cursor.is_none());
        let cold = rust_cli::PARSES.get();
        let (again, cursor) = paged_test_impact(&store, &root, 1, TestCursor::default()).unwrap();
        assert!(rust_cli::PARSES.get() > cold);
        assert_eq!(again.tests.total, None);
        assert!(cursor.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_rechecks_rust_bindings_outside_the_git_snapshot() {
        let root = impact_repo(
            "rust_manifest",
            &[
                (".gitignore", "Cargo.toml\n"),
                ("src/lib.rs", "pub mod task;\npub mod spec;\n"),
                ("src/task.rs", "pub fn run() -> u8 { 1 }\n"),
                ("src/spec.rs", "pub fn run() -> u8 { 3 }\n"),
                (
                    "tests/suite.rs",
                    r#"#[test]
fn task_call() { task_core::task::run(); }
#[test]
fn spec_call() { task_core::spec::run(); }
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/task.rs", "pub fn run() -> u8 { 2 }\n");
        let store = index_impact(&root, "rust_manifest");
        let linked = || {
            change_impact(&store, &root, "HEAD", 1, 100)
                .unwrap()
                .tests
                .items
                .into_iter()
                .filter(|test| test.minimum_depth == Some(1))
                .map(|test| test.symbol.name)
                .collect::<BTreeSet<_>>()
        };
        let both = BTreeSet::from(["task_call".to_string(), "spec_call".to_string()]);
        assert_eq!(linked(), both);
        write_impact_file(
            &root,
            "Cargo.toml",
            &format!("[package]\nname='task-core'\n#{}", "x".repeat(65536)),
        );
        assert_eq!(linked(), both);
        write_impact_file(&root, "Cargo.toml", "[package]\nname='task-core'\n");
        let manifest = root.join("Cargo.toml");
        let _hook =
            install_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck, move || {
                std::fs::write(manifest, "[package]\nname='other'\n").unwrap();
            });
        assert_eq!(
            change_impact(&store, &root, "HEAD", 1, 100).unwrap_err(),
            ChangeImpactError::SnapshotChanged
        );
        assert_eq!(linked(), both);
        write_impact_file(&root, "Cargo.toml", "[package]\nname='task-core'\n");
        assert_eq!(linked(), BTreeSet::from(["task_call".to_string()]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_scopes_rust_module_seeds_before_following_callers() {
        let module = "pub mod helpers {\n    pub fn other() {}\n}\n";
        let root = impact_repo(
            "module_seeds",
            &[
                ("src/left.rs", module),
                ("src/right/mod.rs", module),
                (
                    "src/lib.rs",
                    r#"mod left;
mod right;
#[test]
fn genuine() { crate::left::helpers::other(); }
fn unrelated() { crate::right::helpers::other(); }
#[test]
fn indirect() { unrelated(); }
#[test]
fn both() { unrelated(); crate::left::helpers::other(); }
mod nested {
    pub mod helpers { pub fn other() {} }
}
#[test]
fn nested_call() { crate::nested::helpers::other(); }
"#,
                ),
            ],
        );
        write_impact_file(
            &root,
            "src/left.rs",
            &module.replace(
                "mod helpers {",
                "mod helpers {\n    pub use self::other as added;",
            ),
        );
        let store = index_impact(&root, "module_seeds");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let test = |name| {
            response
                .tests
                .items
                .iter()
                .find(|t| t.symbol.name == name)
                .unwrap()
        };
        for name in ["genuine", "both"] {
            assert_eq!(test(name).minimum_depth, Some(1));
            assert!(test(name)
                .evidence
                .iter()
                .any(|entry| entry.seed.as_ref().is_some_and(|s| {
                    s.file == "src/left.rs"
                        && s.name == "helpers"
                        && s.name_resolution_count == Some(3)
                })));
        }
        assert_eq!(test("indirect").classification, "heuristic");
        assert_eq!(test("nested_call").classification, "heuristic");
        assert!(!response
            .impact
            .items
            .iter()
            .any(|item| item.symbol.name == "unrelated"));
        drop(store);
        write_impact_file(
            &root,
            "src/right/mod.rs",
            &module.replace(
                "mod helpers {",
                "mod helpers {\n    pub use self::other as exported;",
            ),
        );
        let both = index_impact(&root, "both_module_seeds");
        let response = change_impact(&both, &root, "HEAD", 3, 100).unwrap();
        let sources = |name| {
            response
                .tests
                .items
                .iter()
                .find(|t| t.symbol.name == name)
                .unwrap()
                .evidence
                .iter()
                .filter_map(|e| e.seed.as_ref().map(|seed| seed.file.as_str()))
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(sources("genuine"), BTreeSet::from(["src/left.rs"]));
        assert_eq!(sources("indirect"), BTreeSet::from(["src/right/mod.rs"]));
        assert_eq!(
            sources("both"),
            BTreeSet::from(["src/left.rs", "src/right/mod.rs"])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_limits_private_rust_methods_to_their_module_tree() {
        let local = r#"struct Scan<'a>(&'a str);
impl Scan<'_> {
    fn read(&self) -> u8 { 1 }
    fn value(&self) -> u8 { self.read() }
}
#[test]
fn in_module() { Scan("").value(); }
mod child;
"#;
        let root = impact_repo(
            "private_tree",
            &[
                ("src/lib.rs", "mod local;\nmod remote;\n"),
                ("src/local.rs", local),
                (
                    "src/local/child.rs",
                    "#[test]\nfn in_child() { super::Scan(\"\").read(); }\n",
                ),
                (
                    "src/remote.rs",
                    r#"struct Scan;
impl Scan {
    fn new() -> Self { Scan }
    fn read(&self) { std::fs::read("file").unwrap(); }
}
fn unrelated() { Scan::new().read(); }
#[test]
fn across_modules() { unrelated(); }
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/local.rs", &local.replace("{ 1 }", "{ 2 }"));
        let store = index_impact(&root, "private_tree");
        let (page, next) = paged_test_impact(&store, &root, 3, TestCursor::default()).unwrap();
        assert_eq!(page.tests.total, Some(3));
        assert!(next.is_none());
        let depths: BTreeMap<_, _> = page
            .tests
            .items
            .iter()
            .map(|case| (case.symbol.name.as_str(), case.minimum_depth))
            .collect();
        assert_eq!(depths["in_child"], Some(1));
        assert_eq!(depths["in_module"], Some(2));
        assert_eq!(depths["across_modules"], None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_checks_rust_receiver_shape_and_visible_type_before_following_callers() {
        let source = r#"pub struct Reader;
impl Reader {
    pub fn open() -> u8 { 1 }

    pub fn read(&self) -> u8 { 1 }
}
pub fn status() -> u8 { 1 }
"#;
        let root = impact_repo(
            "rust_call_shape",
            &[
                ("src/lib.rs", source),
                (
                    "src/main.rs",
                    r#"struct Report;
impl Report { fn status() {} }
mod checks;
"#,
                ),
                (
                    "src/checks.rs",
                    r#"use super::*;
mod tests {
    use super::*;
    #[test]
    fn associated() { Report::status(); }
    #[test]
    fn free() { app::status(); }
    #[test]
    fn receiver() { app::Reader.read(); }
    #[test]
    fn builder() { std::fs::OpenOptions::new().open("path"); }
    #[test]
    fn qualified() { std::fs::File::open("path"); }
    #[test]
    fn imported() {
        use std::fs::File;
        File::open("path");
    }
}
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/lib.rs", &source.replace("{ 1 }", "{ 2 }"));
        let store = index_impact(&root, "rust_call_shape");
        let tests = change_impact(&store, &root, "HEAD", 1, 100).unwrap().tests;
        let linked: BTreeSet<_> = tests
            .items
            .iter()
            .filter(|test| test.minimum_depth.is_some())
            .map(|test| test.symbol.name.as_str())
            .collect();
        assert_eq!(linked, BTreeSet::from(["free", "receiver"]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_checks_external_type_bindings_and_preserves_ambiguous_calls() {
        let source = "pub struct Reader;\nimpl Reader {\n    pub fn open() -> u8 { 1 }\n}\n";
        let manifest = "[package]\nname='app'\n[dependencies]\nbackend={version='1'}\n";
        let root = impact_repo(
            "rust_imported_types",
            &[
                (".gitignore", "Cargo.toml\n"),
                ("src/lib.rs", source),
                (
                    "src/main.rs",
                    r#"use backend::Connection;
mod tests {
    use super::*;
    #[test]
    fn inherited() { Connection::open(); }
    #[test]
    fn renamed() {
        use app::Reader as Connection;
        Connection::open();
    }
}
"#,
                ),
                (
                    "tests/client.rs",
                    r#"use backend::Connection;
#[test]
fn qualified() { backend::Connection::open(); }
#[test]
fn imported() { Connection::open(); }
#[test]
fn shadowed() {
    use app::Reader as Connection;
    Connection::open();
}
#[test]
fn unresolved() { unknown::Connection::open(); }
"#,
                ),
                (
                    "tests/local.rs",
                    r#"mod backend { pub use app::Reader as Connection; }
#[test]
fn local() { backend::Connection::open(); }
"#,
                ),
            ],
        );
        write_impact_file(&root, "Cargo.toml", manifest);
        write_impact_file(&root, "src/lib.rs", &source.replace('1', "2"));
        let store = index_impact(&root, "rust_imported_types");
        let impact = || {
            change_impact(&store, &root, "HEAD", 1, 100)
                .unwrap()
                .tests
                .items
                .into_iter()
                .filter(|test| test.minimum_depth.is_some())
                .map(|test| test.symbol.name)
                .collect::<BTreeSet<_>>()
        };
        let expected = ["local", "shadowed", "renamed", "unresolved"].map(str::to_owned);
        assert_eq!(impact(), BTreeSet::from(expected));
        write_impact_file(
            &root,
            "Cargo.toml",
            &manifest.replace("version='1'", "workspace=true"),
        );
        assert_eq!(
            impact(),
            BTreeSet::from(
                [
                    "local",
                    "shadowed",
                    "renamed",
                    "unresolved",
                    "imported",
                    "qualified",
                    "inherited"
                ]
                .map(str::to_owned)
            )
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_respects_rust_owners_without_losing_aliases_or_trait_methods() {
        let source = r#"pub struct Reader;
impl Reader {
    pub fn open() -> u8 { 1 }
    pub fn current() -> u8 { Self::open() }
}
pub trait Inspect { fn inspect(&self) -> u8; }
impl Inspect
    for Reader {
    fn inspect(&self) -> u8 { 1 }
}
"#;
        let root = impact_repo(
            "rust_owners",
            &[
                ("src/reader.rs", source),
                (
                    "src/lib.rs",
                    r#"mod reader;
struct Other;
impl Other { fn open() -> u8 { 3 } }
#[test]
fn wrong_owner() { Other::open(); }
mod local_owner {
    use crate::Other;
    #[test]
    fn wrong_import() { Other::open(); }
    #[test]
    fn wrong_path() { crate::Other::open(); }
}
mod nested {
    use crate::reader::Reader as Other;
    #[test]
    fn imported() { Other::open(); }
}
mod by_type {
    type Other = crate::reader::Reader;
    #[test]
    fn type_alias() { Other::open(); }
}
#[test]
fn via_self() { reader::Reader::current(); }
#[test]
fn via_trait() {
    use reader::Inspect;
    let r = reader::Reader;
    r.inspect();
}
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/reader.rs", &source.replace("{ 1 }", "{ 2 }"));
        let store = index_impact(&root, "rust_owners");
        let response = change_impact(&store, &root, "HEAD", 2, 100).unwrap();
        let seeds = |name| {
            response
                .tests
                .items
                .iter()
                .find(|t| t.symbol.name == name)
                .unwrap()
                .evidence
                .iter()
                .filter_map(|e| e.seed.as_ref().map(|seed| seed.name.as_str()))
                .collect::<BTreeSet<_>>()
        };
        assert!(seeds("imported").contains("open"));
        assert!(seeds("type_alias").contains("open"));
        assert!(seeds("via_self").contains("open"));
        assert!(seeds("via_trait").contains("inspect"));
        assert!(seeds("wrong_owner").is_empty());
        assert!(seeds("wrong_import").is_empty());
        assert!(seeds("wrong_path").is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_follows_rust_method_owners_through_parent_imports() {
        let reader = "pub struct Reader;\nimpl Reader {\n    pub fn load() -> u8 { 1 }\n}\n";
        let root = impact_repo(
            "parent_imports",
            &[
                ("src/lib.rs", "mod reader;\nmod codec;\nmod worker;\n"),
                ("src/reader.rs", reader),
                ("src/codec/mod.rs", "pub mod cache;\nmod client;\n"),
                (
                    "src/codec/cache.rs",
                    r#"pub struct Cache;
impl Cache { pub fn load() -> u8 { 3 } }
mod tests {
    use super::*;
    #[test]
    fn local_glob() { Cache::load(); }
}
"#,
                ),
                (
                    "src/codec/client.rs",
                    r#"use super::cache::{self, Cache};
fn cached() -> u8 { cache::Cache::load() }
mod tests {
    use super::*;
    #[test]
    fn parent_import() { Cache::load(); }
    #[test]
    fn module_import() { cached(); }
    #[test]
    fn local_alias() {
        use crate::reader::Reader as Cache;
        Cache::load();
    }
}
"#,
                ),
                (
                    "src/worker.rs",
                    "use crate::codec::cache::Cache;\nmod child;\n",
                ),
                (
                    "src/worker/child.rs",
                    r#"use super::*;
mod tests {
    use super::*;
    #[test]
    fn inherited_twice() { Cache::load(); }
}
mod shadow {
    use super::*;
    use crate::reader::Reader as Cache;
    #[test]
    fn named_alias() { Cache::load(); }
}
mod uncertain {
    use super::*;
    use crate::reader::*;
    #[test]
    fn competing_globs() { Cache::load(); }
    #[test]
    fn real_owner() { Reader::load(); }
}
"#,
                ),
            ],
        );
        write_impact_file(&root, "src/reader.rs", &reader.replace("{ 1 }", "{ 2 }"));
        let store = index_impact(&root, "parent_imports");
        let (page, next) = paged_test_impact(&store, &root, 3, TestCursor::default()).unwrap();
        assert!(next.is_none());
        let depths: BTreeMap<_, _> = page
            .tests
            .items
            .iter()
            .map(|case| (case.symbol.name.as_str(), case.minimum_depth))
            .collect();
        assert_eq!(
            depths,
            BTreeMap::from([
                ("competing_globs", Some(1)),
                ("inherited_twice", None),
                ("local_alias", Some(1)),
                ("local_glob", None),
                ("module_import", None),
                ("named_alias", Some(1)),
                ("parent_import", None),
                ("real_owner", Some(1)),
            ])
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_keeps_rust_callers_in_scope_across_hops() {
        let source = "fn changed() -> u8 { 1 }\npub fn run() -> u8 { changed() }\nmod tests;\n";
        let root = impact_repo(
            "scoped_callers",
            &[
                ("src/active.rs", source),
                (
                    "src/active/tests.rs",
                    "use super::*;\n#[test]\nfn from_parent() { run(); }\n",
                ),
                ("src/other.rs", "pub fn run() -> u8 { 3 }\nmod tests;\n"),
                (
                    "src/other/tests.rs",
                    r#"use super::*;
struct Task;
impl Task { fn invoke(&self) { run(); } }
#[test]
fn different_parent() { run(); }
#[test]
fn competing_glob() {
    use crate::active::*;
    run();
}
#[test]
fn inside_method() { Task.invoke(); }
#[test]
fn override_parent() {
    use crate::active::run;
    run();
}
"#,
                ),
                (
                    "src/lib.rs",
                    r#"mod active;
mod other;
use crate::active as alias;
#[test]
fn qualified() { assert_eq!(crate::active::run(), 2); }
#[test]
fn aliased() { alias::run(); }
#[test]
fn wrong_path() { crate::other::run(); }
struct Worker;
impl Worker { fn run() {} }
mod local {
    use super::*;
    fn run() {}
    #[test]
    fn shadowed() { run(); }
    #[test]
    fn associated() { Worker::run(); }
    #[test]
    fn local_override() {
        use crate::active::run;
        run();
    }
    #[test]
    fn still_linked() { run(); crate::active::run(); }
}
mod imported {
    use crate::other::run;
    #[test]
    fn via_import() { run(); }
}
mod real {
    use crate::active::run;
    #[test]
    fn via_active() { run(); }
}
"#,
                ),
                (
                    "tests/test_tool.py",
                    "import subprocess\ndef test_tool():\n    subprocess.run(['true'])\n",
                ),
            ],
        );
        write_impact_file(&root, "src/active.rs", &source.replace('1', "2"));
        let store = index_impact(&root, "scoped_callers");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let linked: BTreeSet<_> = response
            .tests
            .items
            .iter()
            .filter_map(|test| {
                test.minimum_depth
                    .map(|depth| (test.symbol.name.as_str(), depth))
            })
            .collect();
        assert_eq!(
            linked,
            BTreeSet::from(
                [
                    "qualified",
                    "aliased",
                    "still_linked",
                    "via_active",
                    "local_override",
                    "from_parent",
                    "competing_glob",
                    "override_parent",
                ]
                .map(|name| (name, 2))
            )
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_keeps_the_changed_platform_variant_in_the_local_scope() {
        let baseline = r#"#[cfg(unix)]
fn dispatch() -> u32 { 1 }
#[cfg(not(unix))]
fn dispatch() -> u32 { 2 }
#[test]
fn uses_native_dispatch() { assert!(dispatch() > 0); }
"#;
        let root = impact_repo("cfg_dispatch", &[("src/lib.rs", baseline)]);
        write_impact_file(&root, "src/lib.rs", &baseline.replace('1', "3"));
        let store = index_impact(&root, "cfg_dispatch");
        let response = change_impact(&store, &root, "HEAD", 1, 100).unwrap();
        let [test] = response.tests.items.as_slice() else {
            panic!("expected one test")
        };
        assert_eq!(test.symbol.name, "uses_native_dispatch");
        assert_eq!(test.minimum_depth, Some(1));
        assert!(test.evidence.iter().any(|e| e
            .seed
            .as_ref()
            .is_some_and(|s| s.name == "dispatch"
                && s.line == 2
                && s.name_resolution_count == Some(2))));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_classifies_inline_rust_tests() {
        let baseline = r#"fn target() -> u8 {
    1
}
fn helper() -> u8 { target() }
fn test_helper() -> u8 { target() }
#[cfg(test)]
mod checks {
    #[test]
    fn checks_target() { let _ = super::target(); }
    #[tokio::test]
    async fn checks_tokio() { let _ = super::target(); }
    #[async_std::test]
    async fn checks_async_std() { let _ = super::target(); }
    #[test]
    fn checks_via_helper() { let _ = super::helper(); }
    #[test]
    fn isolated_check() { let _ = 17; }
    fn test_unmarked_helper() { let _ = super::target(); }
}
"#;
        let root = impact_repo("inline_rust_tests", &[("src/lib.rs", baseline)]);
        write_impact_file(
            &root,
            "src/lib.rs",
            &baseline.replacen("    1\n", "    2\n", 1),
        );
        let store = index_impact(&root, "inline_rust_tests");

        for depth in [1, 2] {
            let response = change_impact(&store, &root, "HEAD", depth, 100).unwrap();
            assert!(response
                .changes
                .symbols
                .items
                .iter()
                .any(|symbol| { symbol.name == "target" && symbol.change == "body_changed" }));
            assert_eq!(response.tests.total, Some(5));
            assert!(!response.tests.truncated);
            for name in ["test_helper", "test_unmarked_helper"] {
                assert!(response
                    .impact
                    .items
                    .iter()
                    .any(|item| item.symbol.name == name));
                assert!(!response
                    .tests
                    .items
                    .iter()
                    .any(|item| item.symbol.name == name));
            }
            for name in ["checks_target", "checks_tokio", "checks_async_std"] {
                let candidate = response
                    .tests
                    .items
                    .iter()
                    .find(|item| item.symbol.name == name)
                    .unwrap();
                assert_eq!(candidate.classification, "direct");
                assert_eq!(candidate.minimum_depth, Some(1));
                assert_eq!(candidate.confidence, "medium");
                assert!(candidate.evidence.iter().any(|evidence| {
                    evidence.kind == "graph_seed"
                        && evidence
                            .seed
                            .as_ref()
                            .is_some_and(|seed| seed.name == "target")
                }));
            }
            let transitive = response
                .tests
                .items
                .iter()
                .find(|item| item.symbol.name == "checks_via_helper")
                .unwrap();
            if depth == 1 {
                assert_eq!(transitive.classification, "heuristic");
                assert_eq!(transitive.minimum_depth, None);
                assert_eq!(transitive.confidence, "low");
            } else {
                assert_eq!(transitive.classification, "transitive");
                assert_eq!(transitive.minimum_depth, Some(2));
                assert_eq!(transitive.confidence, "medium");
            }
            let isolated = response
                .tests
                .items
                .iter()
                .find(|item| item.symbol.name == "isolated_check")
                .unwrap();
            assert_eq!(isolated.classification, "heuristic");
            assert_eq!(isolated.minimum_depth, None);
            assert_eq!(isolated.confidence, "low");
            assert_eq!(
                isolated.evidence,
                vec![TestEvidence {
                    dispatch: None,
                    kind: "same_component_test_attribute".into(),
                    seed: None,
                    component: Some("src".into()),
                }]
            );
            assert!(response.tests.items.iter().all(|candidate| {
                candidate.symbol.file == "src/lib.rs"
                    && candidate
                        .evidence
                        .iter()
                        .any(|evidence| evidence.kind == "same_component_test_attribute")
                    && !candidate
                        .evidence
                        .iter()
                        .any(|evidence| evidence.kind == "same_component_test_filename")
            }));
        }
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_returns_changed_inline_test_at_depth_zero() {
        let baseline = r#"#[cfg(test)]
mod checks {
    #[test]
    fn checks_value() {
        let observed = 1;
        assert_eq!(observed, 1);
    }
}
"#;
        let root = impact_repo("changed_inline_test", &[("src/lib.rs", baseline)]);
        write_impact_file(
            &root,
            "src/lib.rs",
            &baseline.replace("let observed = 1;", "let observed = 2;"),
        );
        let store = index_impact(&root, "changed_inline_test");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert!(response
            .changes
            .symbols
            .items
            .iter()
            .any(|symbol| { symbol.name == "checks_value" && symbol.change == "body_changed" }));
        let candidate = response
            .tests
            .items
            .iter()
            .find(|test| test.symbol.name == "checks_value")
            .unwrap();
        assert_eq!(candidate.classification, "direct");
        assert_eq!(candidate.minimum_depth, Some(0));
        assert_eq!(candidate.confidence, "high");
        assert_eq!(
            candidate
                .evidence
                .iter()
                .map(|evidence| evidence.kind.as_str())
                .collect::<Vec<_>>(),
            vec!["changed_test_symbol", "same_component_test_attribute"]
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_tracks_test_attribute_addition_and_removal() {
        let plain = "fn checks_value() { assert_eq!(2 + 2, 4); }\n";
        let marked = "#[test]\n// Still belongs to the function.\nfn checks_value() { assert_eq!(2 + 2, 4); }\n";
        for (label, before, after, is_test, line) in [
            ("test_attribute_added", plain, marked, true, 3),
            ("test_attribute_removed", marked, plain, false, 1),
        ] {
            let root = impact_repo(label, &[("src/lib.rs", before)]);
            write_impact_file(&root, "src/lib.rs", after);
            let store = index_impact(&root, label);
            let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
            assert_eq!(response.changes.symbols.items.len(), 1);
            let changed = &response.changes.symbols.items[0];
            assert_eq!(changed.name, "checks_value");
            assert_eq!(changed.change, "signature_changed");
            assert_eq!(changed.line, line);
            assert!(!response.changes.symbols.truncated);
            assert!(!response.tests.truncated);
            if is_test {
                assert_eq!(response.tests.items.len(), 1);
                let test = &response.tests.items[0];
                assert_eq!(test.symbol.name, "checks_value");
                assert_eq!(test.classification, "direct");
                assert_eq!(test.minimum_depth, Some(0));
                assert_eq!(test.confidence, "high");
                let evidence = test
                    .evidence
                    .iter()
                    .find(|e| e.kind == "changed_test_symbol")
                    .unwrap();
                let seed = evidence.seed.as_ref().unwrap();
                assert_eq!(seed.name, "checks_value");
                assert_eq!(seed.change, "signature_changed");
                assert_eq!(seed.line, line);
            } else {
                assert!(response.tests.items.is_empty());
                assert_eq!(response.tests.total, Some(0));
            }
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn change_impact_attribute_arguments_seed_test_callers() {
        let baseline = r#"#[cfg(feature = "before")]
fn value() -> u8 { 1 }
#[test]
fn checks_value() { assert_eq!(value(), 1); }
"#;
        let root = impact_repo("attribute_arguments", &[("src/lib.rs", baseline)]);
        write_impact_file(
            &root,
            "src/lib.rs",
            &baseline.replace("\"before\"", "\"after\""),
        );
        let store = index_impact(&root, "attribute_arguments");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert_eq!(response.changes.symbols.items.len(), 1);
        assert_eq!(response.changes.symbols.items[0].name, "value");
        assert_eq!(
            response.changes.symbols.items[0].change,
            "signature_changed"
        );
        assert_eq!(response.tests.items.len(), 1);
        let test = &response.tests.items[0];
        assert_eq!(test.symbol.name, "checks_value");
        assert_eq!(test.classification, "direct");
        assert_eq!(test.minimum_depth, Some(1));
        let seed = test
            .evidence
            .iter()
            .find(|e| e.kind == "graph_seed")
            .unwrap()
            .seed
            .as_ref()
            .unwrap();
        assert_eq!(seed.name, "value");
        assert_eq!(seed.change, "signature_changed");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_tracks_python_decorator_edits_on_tests() {
        let plain = "import pytest\ndef test_value(value):\n    assert value > 0\n";
        let marked = "import pytest\n@pytest.mark.parametrize(\"value\", [1])\ndef test_value(value):\n    assert value > 0\n";
        let changed = marked.replace("[1]", "[2]");
        for (label, before, after, line) in [
            ("python_decorator_added", plain, marked, 3),
            ("python_decorator_removed", marked, plain, 2),
            ("python_decorator_arguments", marked, changed.as_str(), 3),
        ] {
            let root = impact_repo(label, &[("tests/test_values.py", before)]);
            write_impact_file(&root, "tests/test_values.py", after);
            let store = index_impact(&root, label);
            let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
            assert_eq!(response.changes.symbols.items.len(), 1);
            let changed = &response.changes.symbols.items[0];
            assert_eq!(changed.name, "test_value");
            assert_eq!(changed.change, "signature_changed");
            assert_eq!(changed.line, line);
            assert!(!response.changes.symbols.truncated);
            assert_eq!(response.tests.total, Some(1));
            assert!(!response.tests.truncated);
            let test = &response.tests.items[0];
            assert_eq!(test.symbol.name, "test_value");
            assert_eq!(test.classification, "direct");
            assert_eq!(test.minimum_depth, Some(0));
            assert_eq!(test.confidence, "high");
            let seed = test
                .evidence
                .iter()
                .find(|e| e.kind == "changed_test_symbol")
                .unwrap()
                .seed
                .as_ref()
                .unwrap();
            assert_eq!(seed.name, "test_value");
            assert_eq!(seed.change, "signature_changed");
            assert_eq!(seed.line, line);
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn change_impact_python_decorator_arguments_seed_test_callers() {
        let baseline = "@cache(timeout=1)\ndef value():\n    return 1\n";
        let root = impact_repo(
            "python_decorator_callers",
            &[
                ("src/app.py", baseline),
                (
                    "src/test_app.py",
                    "from src.app import value\ndef test_value():\n    assert value() == 1\n",
                ),
            ],
        );
        write_impact_file(
            &root,
            "src/app.py",
            &baseline.replace("timeout=1", "timeout=2"),
        );
        let store = index_impact(&root, "python_decorator_callers");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert_eq!(response.changes.symbols.items.len(), 1);
        assert_eq!(response.changes.symbols.items[0].name, "value");
        assert_eq!(
            response.changes.symbols.items[0].change,
            "signature_changed"
        );
        let test = response
            .tests
            .items
            .iter()
            .find(|t| t.symbol.name == "test_value")
            .unwrap();
        assert_eq!(test.classification, "direct");
        assert_eq!(test.minimum_depth, Some(1));
        let seed = test
            .evidence
            .iter()
            .find(|e| e.kind == "graph_seed")
            .unwrap()
            .seed
            .as_ref()
            .unwrap();
        assert_eq!(seed.name, "value");
        assert_eq!(seed.change, "signature_changed");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_python_method_decorator_keeps_containing_class_seed() {
        let baseline = "class TestSuite:\n    @pytest.mark.parametrize(\"value\", [1])\n    def test_value(self, value):\n        assert value > 0\n    def test_other(self):\n        assert True\n";
        let root = impact_repo(
            "python_method_decorator",
            &[("tests/test_values.py", baseline)],
        );
        write_impact_file(
            &root,
            "tests/test_values.py",
            &baseline.replace("[1]", "[2]"),
        );
        let store = index_impact(&root, "python_method_decorator");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let seeds = &response.changes.symbols.items;
        assert!(seeds.iter().any(|s| s.name == "test_value"
            && s.kind == "method"
            && s.change == "signature_changed"
            && s.line == 3));
        // The decorator is outside the method range but inside the class body.
        assert!(seeds
            .iter()
            .any(|s| s.name == "TestSuite" && s.change == "body_changed"));
        assert!(!seeds.iter().any(|s| s.name == "test_other"));
        let test = response
            .tests
            .items
            .iter()
            .find(|t| t.symbol.name == "test_value")
            .unwrap();
        assert_eq!(test.classification, "direct");
        assert_eq!(test.minimum_depth, Some(0));
        assert!(test.evidence.iter().any(|e| e.kind == "changed_test_symbol"
            && e.seed
                .as_ref()
                .is_some_and(|s| s.name == "test_value" && s.change == "signature_changed")));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changed_same_name_tests_keep_their_own_lines_and_evidence() {
        let baseline = "class TestA:\n    def test_run(self):\n        assert 1 > 0\n\nclass TestB:\n    def test_run(self):\n        assert 2 > 0\n";
        for (label, current, expected_lines, expected_change) in [
            (
                "scoped_test_body",
                baseline.replace("assert 2", "assert 20"),
                vec![6],
                "body_changed",
            ),
            (
                "scoped_test_header",
                baseline.replace(
                    "class TestB:\n    def test_run(self):",
                    "class TestB:\n    def test_run(self, flag=False):",
                ),
                vec![6],
                "signature_changed",
            ),
            (
                "scoped_tests_both",
                baseline
                    .replace("assert 1", "assert 10")
                    .replace("assert 2", "assert 20"),
                vec![2, 6],
                "body_changed",
            ),
        ] {
            let root = impact_repo(label, &[("tests/test_scopes.py", baseline)]);
            write_impact_file(&root, "tests/test_scopes.py", &current);
            let store = index_impact(&root, label);
            let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
            let changed = response
                .changes
                .symbols
                .items
                .iter()
                .filter(|s| s.name == "test_run")
                .collect::<Vec<_>>();
            assert_eq!(
                changed.iter().map(|s| s.line).collect::<Vec<_>>(),
                expected_lines
            );
            assert!(changed.iter().all(|s| s.change == expected_change));
            let direct = response
                .tests
                .items
                .iter()
                .filter(|t| t.symbol.name == "test_run" && t.minimum_depth == Some(0))
                .collect::<Vec<_>>();
            assert_eq!(
                direct.iter().map(|t| t.symbol.line).collect::<Vec<_>>(),
                expected_lines
            );
            for test in direct {
                assert_eq!(test.classification, "direct");
                assert_eq!(test.confidence, "high");
                let evidence = test
                    .evidence
                    .iter()
                    .filter(|e| e.kind == "changed_test_symbol")
                    .collect::<Vec<_>>();
                assert_eq!(evidence.len(), 1);
                let seed = evidence[0].seed.as_ref().unwrap();
                assert_eq!(seed.line, test.symbol.line);
                assert_eq!(seed.change, expected_change);
            }
            assert!(!response.tests.truncated);
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn removed_test_does_not_mark_a_surviving_same_name_test_at_the_old_line() {
        let baseline = "class TestA:\n    def test_run(self):\n        assert 1 > 0\n\nclass TestB:\n    def test_run(self):\n        assert 2 > 0\n";
        let root = impact_repo("removed_scoped_test", &[("tests/test_scopes.py", baseline)]);
        write_impact_file(
            &root,
            "tests/test_scopes.py",
            "class TestB:\n    def test_run(self):\n        assert 2 > 0\n",
        );
        let store = index_impact(&root, "removed_scoped_test");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert!(response
            .changes
            .symbols
            .items
            .iter()
            .any(|s| s.name == "test_run" && s.change == "removed" && s.line == 2));
        assert!(response
            .changes
            .symbols
            .items
            .iter()
            .all(|s| s.change == "removed"));
        let surviving = response
            .tests
            .items
            .iter()
            .find(|t| t.symbol.name == "test_run" && t.symbol.line == 2)
            .unwrap();
        assert_eq!(surviving.classification, "heuristic");
        assert_eq!(surviving.minimum_depth, None);
        assert!(!surviving
            .evidence
            .iter()
            .any(|e| e.kind == "changed_test_symbol"));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn change_impact_rejects_stale_or_wrong_root_index() {
        let root = impact_repo(
            "root_stale",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        let store = index_impact(&root, "root_stale");
        store.set_meta("index_root", "/definitely/wrong").unwrap();
        assert_eq!(
            change_impact(&store, &root, "HEAD", 3, 100).unwrap_err(),
            ChangeImpactError::RootMismatch
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_rejects_same_mtime_changed_content_as_stale() {
        let root = impact_repo(
            "same_mtime",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        let store = index_impact(&root, "same_mtime");
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        assert_eq!(
            change_impact(&store, &root, "HEAD", 3, 100).unwrap_err(),
            ChangeImpactError::IndexStale
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_normalizes_subdirectory_root() {
        let root = impact_repo("subdir", &[("src/app.py", "def value():\n    return 1\n")]);
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "subdir");
        let response = change_impact(&store, &root.join("src"), "HEAD", 3, 100).unwrap();
        assert_eq!(response.scope.repository_relative_root, "src");
        assert!(response
            .changes
            .files
            .items
            .iter()
            .any(|file| file.path == "src/app.py"));
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn change_impact_rejects_a_backslash_subdirectory_alias() {
        let root = impact_repo(
            "backslash_subdir",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        let store = index_impact(&root, "backslash_subdir");
        let aliased_scope = root.join(r"src\scope");
        std::fs::create_dir(&aliased_scope).unwrap();

        assert_eq!(
            change_impact(&store, &aliased_scope, "HEAD", 3, 100).unwrap_err(),
            ChangeImpactError::RootMismatch
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_skips_graph_when_seed_limit_overflows() {
        let mut baseline = String::new();
        let mut current = String::new();
        for index in 0..=CHANGE_SEED_LIMIT {
            baseline.push_str(&format!("def seed_{index}():\n    return 1\n\n"));
            current.push_str(&format!("def seed_{index}():\n    return 2\n\n"));
        }
        let root = impact_repo("seed_overflow", &[("src/many.py", &baseline)]);
        write_impact_file(&root, "src/many.py", &current);
        let store = index_impact(&root, "seed_overflow");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert!(response.impact.truncated);
        assert_eq!(
            response.impact.truncation_reason.as_deref(),
            Some("work_limit")
        );
        assert!(response.impact.items.is_empty());
        assert_eq!(response.affected_components.total, None);
        assert!(response.affected_components.truncated);
        assert_eq!(
            response.affected_components.truncation_reason.as_deref(),
            Some("work_limit")
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn graph_seed_limit_covers_changed_definitions_with_shared_names() {
        assert_eq!(graph_seed_limit_reason(1, CHANGE_SEED_LIMIT), None);
        assert_eq!(
            graph_seed_limit_reason(1, CHANGE_SEED_LIMIT + 1),
            Some("changed_seed_evidence_work_limit")
        );
        assert_eq!(
            graph_seed_limit_reason(CHANGE_SEED_LIMIT + 1, 1),
            Some("changed_seed_work_limit")
        );
    }

    #[test]
    fn change_impact_never_claims_focused_tests_replace_full_gate() {
        let root = impact_repo("caveat", &[("src/app.py", "def value():\n    return 1\n")]);
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "caveat");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert!(response.impact.items.is_empty());
        assert!(response
            .precision_notes
            .contains(&"focused_tests_do_not_replace_full_gate".to_string()));
        assert!(response.precision_notes.contains(
            &"test_candidates_are_static_and_do_not_prove_execution_or_assertion_coverage"
                .to_string()
        ));
        assert!(response
            .precision_notes
            .contains(&"empty_result_does_not_prove_no_dependencies".to_string()));
        assert!(response
            .precision_notes
            .contains(&"references_do_not_prove_invocation".to_string()));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_schema_v1_matches_committed_non_empty_golden() {
        let root = impact_repo(
            "non_empty_golden",
            &[
                (
                    "core/app.py",
                    "def target():\n    return 1\n\ndef helper():\n    return target()\n",
                ),
                (
                    "core/test_core.py",
                    "from core.app import target, helper\n\ndef test_direct():\n    return target()\n\ndef test_transitive():\n    return helper()\n\ndef test_heuristic():\n    return True\n",
                ),
                (
                    "api/entry.py",
                    "from core.app import target\n\ndef external_caller():\n    return target()\n",
                ),
            ],
        );
        write_impact_file(
            &root,
            "core/app.py",
            "def target():\n    return 2\n\ndef helper():\n    return target()\n",
        );
        write_impact_file(
            &root,
            "core/test_core.py",
            "from core.app import target, helper\n\ndef test_direct():\n    assert target() == 2\n    return target()\n\ndef test_transitive():\n    return helper()\n\ndef test_heuristic():\n    return True\n",
        );
        let store = index_impact(&root, "non_empty_golden");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let mut full = serde_json::to_string_pretty(&response).unwrap();
        full.push('\n');
        assert_eq!(
            full,
            include_str!("../tests/fixtures/change-impact-schema-v1.json").replace("\r\n", "\n")
        );
        let value = serde_json::to_value(&response).unwrap();
        let projection = serde_json::json!({
            "schema_version": value["schema_version"],
            "baseline": value["baseline"],
            "scope": value["scope"],
            "changes": value["changes"],
            "tests": value["tests"],
            "limits": value["limits"],
            "precision_notes": value["precision_notes"],
        });
        let mut projection = serde_json::to_string_pretty(&projection).unwrap();
        projection.push('\n');
        assert_eq!(
            projection,
            include_str!("../tests/fixtures/change-impact-test-projection-v1.json")
                .replace("\r\n", "\n")
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_reports_name_collisions_and_edge_precision() {
        let precision = visible_precision("src/lib.rs");
        assert!(precision.iter().any(|value| value == "medium:syntactic"));
        assert!(precision
            .iter()
            .any(|value| value == "targets:name_based_candidates"));
        let path = tmp_db("impact_collision");
        let store = Store::open(&path).unwrap();
        store
            .insert_symbol("same", "function", "a.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_symbol("same", "function", "b.rs", 1, 2, None, None)
            .unwrap();
        assert_eq!(store.definition_count("same").unwrap(), 2);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn change_impact_marks_same_named_seeds_as_candidate_attribution() {
        let root = impact_repo(
            "same_named_seeds",
            &[
                (
                    "src/first.py",
                    "def shared():\n    return 1\n\ndef first_caller():\n    return shared()\n",
                ),
                (
                    "src/second.py",
                    "def shared():\n    return 1\n\ndef second_caller():\n    return shared()\n",
                ),
            ],
        );
        write_impact_file(
            &root,
            "src/first.py",
            "def shared():\n    return 2\n\ndef first_caller():\n    return shared()\n",
        );
        write_impact_file(
            &root,
            "src/second.py",
            "def shared():\n    return 2\n\ndef second_caller():\n    return shared()\n",
        );
        let store = index_impact(&root, "same_named_seeds");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();

        assert!(response.precision_notes.iter().any(|note| {
            note == "same_named_seed_definitions_are_candidate_attribution_until_definition_resolved"
        }));
        let shared_seeds = response
            .impact
            .items
            .iter()
            .flat_map(|impact| impact.seeds.iter())
            .filter(|seed| seed.name == "shared")
            .collect::<Vec<_>>();
        assert_eq!(shared_seeds.len(), 4);
        assert!(shared_seeds
            .iter()
            .all(|seed| seed.name_resolution_count == Some(2)));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_aggregates_multiple_seeds_deterministically() {
        let mut seeds = [
            SeedEvidence {
                file: "b.rs".into(),
                name: "beta".into(),
                kind: "function".into(),
                line: 2,
                change: "body_changed".into(),
                name_resolution_count: None,
            },
            SeedEvidence {
                file: "a.rs".into(),
                name: "alpha".into(),
                kind: "function".into(),
                line: 1,
                change: "added".into(),
                name_resolution_count: None,
            },
        ];
        seeds.sort();
        assert_eq!(seeds[0].name, "alpha");
        assert_eq!(seeds[1].name, "beta");
    }

    #[test]
    fn change_impact_classifies_direct_transitive_and_heuristic_tests() {
        let root = impact_repo(
            "classifications",
            &[
                (
                    "src/app.py",
                    "def target():\n    return 1\n\ndef helper():\n    return target()\n",
                ),
                (
                    "src/test_impact.py",
                    "from src.app import target, helper\n\ndef test_direct():\n    return target()\n\ndef test_transitive():\n    return helper()\n\ndef test_heuristic():\n    return True\n",
                ),
            ],
        );
        write_impact_file(
            &root,
            "src/app.py",
            "def target():\n    return 2\n\ndef helper():\n    return target()\n",
        );
        let store = index_impact(&root, "classifications");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let classes = response
            .tests
            .items
            .iter()
            .map(|test| (test.symbol.name.as_str(), test.classification.as_str()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(classes.get("test_direct"), Some(&"direct"));
        assert_eq!(classes.get("test_transitive"), Some(&"transitive"));
        assert_eq!(classes.get("test_heuristic"), Some(&"heuristic"));
        for candidate in &response.tests.items {
            assert_eq!(
                candidate.confidence,
                if candidate.classification == "heuristic" {
                    "low"
                } else {
                    "medium"
                }
            );
        }
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_skips_graph_results_at_work_limit() {
        let limited: Collection<ImpactedSymbol> = work_limited_collection(Vec::new());
        assert!(limited.truncated);
        assert_eq!(limited.total, None);
        assert_eq!(limited.truncation_reason.as_deref(), Some("work_limit"));
    }

    #[test]
    fn unguarded_change_impact_recovers_its_local_graph_budget() {
        let root = impact_repo(
            "unguarded_local_graph_limit",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "unguarded_local_graph_limit");
        for index in 0..256 {
            let caller = store
                .insert_symbol(
                    &format!("dense_caller_{index}"),
                    "function",
                    "src/generated.py",
                    index + 1,
                    index + 1,
                    None,
                    None,
                )
                .unwrap();
            store
                .insert_edge(caller, None, "value", "calls", index + 1)
                .unwrap();
        }
        let _local_budget =
            crate::store::override_impact_precision_budget(crate::store::WorkBudget {
                deadline: None,
                op_ticks: Some(1),
            });

        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert!(response
            .precision_notes
            .iter()
            .any(|note| note == "graph_work_limit"));
        assert!(response.impact.truncated);
        assert_eq!(
            response.impact.truncation_reason.as_deref(),
            Some("work_limit")
        );
        assert!(response.tests.truncated);
        assert_eq!(response.tests.total, None);
        assert_eq!(
            response.tests.truncation_reason.as_deref(),
            Some("work_limit")
        );
        assert_eq!(response.affected_components.total, None);
        assert_eq!(
            response.affected_components.truncation_reason.as_deref(),
            Some("work_limit")
        );
        assert_eq!(store.interrupt_source(), None);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_detects_sqlite_data_version_change_through_engine() {
        let root = impact_repo(
            "data_version_race",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "data_version_race");
        let db = store.db_path().to_path_buf();
        let _hook =
            install_impact_test_hook(ImpactTestStage::BeforeDataVersionRecheck, move || {
                let connection = rusqlite::Connection::open(db).unwrap();
                connection
                    .execute(
                        "INSERT INTO meta(key, value) VALUES ('external_race', '1')",
                        [],
                    )
                    .unwrap();
            });
        assert_eq!(
            change_impact(&store, &root, "HEAD", 3, 100).unwrap_err(),
            ChangeImpactError::SnapshotChanged
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_detects_same_status_content_race_through_engine() {
        let root = impact_repo(
            "same_status_race",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "same_status_race");
        let changed = root.join("src/app.py");
        let _hook =
            install_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck, move || {
                std::fs::write(changed, "def value():\n    return 3\n").unwrap();
            });
        assert_eq!(
            change_impact(&store, &root, "HEAD", 3, 100).unwrap_err(),
            ChangeImpactError::SnapshotChanged
        );
        std::fs::remove_dir_all(root).ok();
    }

    // APFS rejects invalid UTF-8 names before Git can observe them. The raw
    // path accounting itself has a platform-independent unit test in `diff`.
    #[cfg(target_os = "linux")]
    #[test]
    fn change_impact_marks_non_utf8_changed_paths_as_partial() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let root = impact_repo(
            "non_utf8_changed_path",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "non_utf8_changed_path");
        let invalid_name = OsString::from_vec(b"untracked-\xff.bin".to_vec());
        std::fs::write(root.join(invalid_name), b"unrepresented").unwrap();

        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();

        assert_eq!(response.changes.files.total, Some(2));
        assert_eq!(response.changes.files.returned, 1);
        assert!(response.changes.files.truncated);
        assert_eq!(
            response.changes.files.truncation_reason.as_deref(),
            Some("non_utf8_path")
        );
        assert!(response
            .precision_notes
            .contains(&"non_utf8_changed_paths_skipped:1".to_string()));
        assert_eq!(
            response.disciplines.scope_incomplete_reason.as_deref(),
            Some("non_utf8_path")
        );
        macro_rules! assert_incomplete_changed_file_scope {
            ($collection:expr) => {
                assert_eq!($collection.total, None);
                assert!($collection.truncated);
                assert_eq!(
                    $collection.truncation_reason.as_deref(),
                    Some("changed_file_scope_non_utf8_path")
                );
            };
        }
        assert_incomplete_changed_file_scope!(response.changes.symbols);
        assert_incomplete_changed_file_scope!(response.affected_components);
        assert_incomplete_changed_file_scope!(response.impact);
        assert_incomplete_changed_file_scope!(response.api_crossings);
        assert_incomplete_changed_file_scope!(response.tests);
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn change_impact_detects_head_or_worktree_snapshot_race() {
        let root = impact_repo(
            "head_race",
            &[("src/app.py", "def value():\n    return 1\n")],
        );
        write_impact_file(&root, "src/app.py", "def value():\n    return 2\n");
        let store = index_impact(&root, "head_race");
        let commit_root = root.clone();
        let _hook =
            install_impact_test_hook(ImpactTestStage::BeforeGitSnapshotRecheck, move || {
                let add = std::process::Command::new("git")
                    .args(["add", "src/app.py"])
                    .current_dir(&commit_root)
                    .status()
                    .unwrap();
                assert!(add.success());
                let commit = std::process::Command::new("git")
                    .args(["commit", "-q", "-m", "race"])
                    .current_dir(&commit_root)
                    .status()
                    .unwrap();
                assert!(commit.success());
            });
        assert_eq!(
            change_impact(&store, &root, "HEAD", 3, 100).unwrap_err(),
            ChangeImpactError::SnapshotChanged
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn test_heuristics_are_scoped_in_sql_and_skip_on_probe_overflow() {
        let path = tmp_db("heuristic_scope");
        let store = Store::open(&path).unwrap();
        for index in 0..501 {
            store
                .insert_symbol(
                    &format!("test_{index}"),
                    "function",
                    &format!("src/tests/test_{index}.py"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
        }
        store
            .insert_symbol(
                "test_outside",
                "function",
                "vendor/test.py",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let rows = store
            .test_symbols_in_components(&["src".to_string()], 501)
            .unwrap();
        assert_eq!(rows.len(), 501);
        assert!(rows
            .iter()
            .all(|symbol| symbol.file_path.starts_with("src/")));
        std::fs::remove_file(path).ok();
    }

    fn heuristic_engine_fixture(name: &str) -> (PathBuf, Store) {
        let root = impact_repo(name, &[("src/app.py", "def target():\n    return 1\n")]);
        write_impact_file(&root, "src/app.py", "def target():\n    return 2\n");
        let store = index_impact(&root, name);
        // These rows have no files behind them. Restoring the recorded commit
        // keeps them out of the source check, so the test measures the caps.
        let bound = store.indexed_commit().unwrap().expect("a recorded commit");
        store
            .seed_files(
                (0..49_999).map(|index| format!("src/tests/a{index:05}.py")),
                0,
            )
            .unwrap();
        store.set_indexed_commit(&bound).unwrap();
        for index in 0..501 {
            store
                .insert_symbol(
                    &format!("helper_{index:03}"),
                    "function",
                    &format!("src/tests/a{index:05}.py"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
        }
        store
            .insert_symbol(
                "test_survives",
                "function",
                "src/tests/a49998.py",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        (root, store)
    }

    #[test]
    fn change_impact_counts_distinct_tests_and_withholds_incomplete_pages() {
        let root = impact_repo(
            "heuristic_symbol_bounds",
            &[("src/app.py", "def target():\n    return 1\n")],
        );
        write_impact_file(&root, "src/app.py", "def target():\n    return 2\n");
        let store = index_impact(&root, "heuristic_symbol_bounds");
        let connection = rusqlite::Connection::open(store.db_path()).unwrap();
        let insert = |start: u32, end: u32| {
            connection
                .execute(
                    "WITH RECURSIVE seq(n) AS (
                         SELECT ?1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?2
                     )
                     INSERT INTO symbols(name, kind, file_path, line_start, line_end)
                     SELECT 'test_value', 'function', 'src/tests/cases.py', n, n FROM seq",
                    [start, end],
                )
                .unwrap();
        };
        let page = || paged_test_impact(&store, &root, 3, TestCursor::default()).unwrap();
        insert(1, 500);
        insert(500, 500);
        connection
            .execute(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end)
                 VALUES ('test_helper', 'function', 'src/test-helper.py', 1, 1)",
                [],
            )
            .unwrap();
        let (first, cursor) = page();
        assert_eq!(first.tests.total, Some(500));
        assert!(!first.tests.truncated);
        assert!(cursor.is_none());
        insert(501, 501);
        let (more, cursor) = page();
        assert_eq!(more.tests.total, Some(501));
        let cursor = cursor.unwrap();
        let (last, next) =
            paged_test_impact(&store, &root, 3, TestCursor::parse(&cursor).unwrap()).unwrap();
        assert_eq!(last.tests.returned, 1);
        assert_eq!(last.tests.items[0].symbol.line, 501);
        assert!(next.is_none());
        connection
            .execute(
                "UPDATE symbols SET name = 'test_alternative' WHERE line_start = 501",
                [],
            )
            .unwrap();
        assert!(matches!(
            paged_test_impact(&store, &root, 3, TestCursor::parse(&cursor).unwrap()),
            Err(ChangeImpactError::SnapshotChanged)
        ));
        insert(502, 49_998);
        let (complete, cursor) = page();
        assert_eq!(complete.tests.total, Some(49_998));
        assert!(cursor.is_some());
        insert(49_999, 49_999);
        let (partial, cursor) = page();
        assert_eq!(partial.tests.total, None);
        assert_eq!(
            partial.tests.truncation_reason.as_deref(),
            Some("work_limit")
        );
        assert_eq!(partial.affected_components.total, None);
        assert!(partial
            .precision_notes
            .iter()
            .any(|note| note == "heuristic_work_limit"));
        assert!(cursor.is_none());
        drop(connection);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn heuristic_path_probe_precedes_test_symbol_cap() {
        let (root, store) = heuristic_engine_fixture("heuristic_engine_boundaries");
        let exact = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert_eq!(exact.tests.total, Some(1));
        assert!(!exact.tests.truncated);
        assert_eq!(exact.tests.items.len(), 1);
        assert_eq!(exact.tests.items[0].symbol.name, "test_survives");
        assert_eq!(exact.tests.items[0].classification, "heuristic");

        let bound = store.indexed_commit().unwrap().expect("a recorded commit");
        store.upsert_file("src/tests/overflow.py", 1, 0).unwrap();
        store.set_indexed_commit(&bound).unwrap();
        let overflow = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        assert_eq!(overflow.tests.total, None);
        assert_eq!(overflow.tests.returned, 0);
        assert!(overflow.tests.items.is_empty());
        assert!(overflow.tests.truncated);
        assert_eq!(
            overflow.tests.truncation_reason.as_deref(),
            Some("work_limit")
        );
        assert!(overflow
            .precision_notes
            .contains(&"heuristic_work_limit".to_string()));
        assert_eq!(overflow.affected_components.total, None);
        assert!(overflow.affected_components.truncated);
        assert_eq!(
            overflow.affected_components.truncation_reason.as_deref(),
            Some("work_limit")
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn test_symbol_markers_exclude_fixtures_and_lifecycle_hooks() {
        assert!(!test_symbol(&mk_sym(
            "setup_method",
            "function",
            "tests/test_app.py",
            1,
            None
        )));
        assert!(!test_symbol(&mk_sym(
            "fixture_value",
            "function",
            "tests/test_app.py",
            1,
            Some(",fixture,")
        )));
        assert!(test_symbol(&mk_sym(
            "test_value",
            "function",
            "tests/test_app.py",
            1,
            None
        )));
    }

    #[test]
    fn inline_test_markers_preserve_scope_exclusions_and_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("graph.db")).unwrap();
        let cases = [
            ("sync_check", Some(",test,"), true),
            ("tokio_check", Some(",tokio::test,"), true),
            ("async_std_check", Some(",async_std::test,"), true),
            ("fact_check", Some(",Fact,"), true),
            ("theory_check", Some(",Theory,"), true),
            ("method_check", Some(",TestMethod,"), true),
            ("case_check", Some(",TestCase,"), true),
            ("parameterized_check", Some(",ParameterizedTest,"), true),
            ("test_helper", None, false),
            ("test_cfg_helper", Some(",cfg,"), false),
            ("setup", Some(",test,"), false),
            ("fixture_check", Some(",fixture,test,"), false),
            ("pytest_fixture_check", Some(",pytest.fixture,test,"), false),
            ("setup_attribute_check", Some(",SetUp,test,"), false),
            ("teardown_attribute_check", Some(",TearDown,test,"), false),
            (
                "substring_check",
                Some(",not_test,tokio::test_extra,"),
                false,
            ),
            ("wrong_case_check", Some(",fact,TOKIO::TEST,"), false),
        ];
        for file in ["src/lib.rs", "src_extra/lib.rs", "lib.rs"] {
            store
                .commit_file(crate::store::PendingFile {
                    path: file.into(),
                    mtime: 1,
                    content_sha256: String::new(),
                    language: "rust".into(),
                    symbols: cases
                        .iter()
                        .enumerate()
                        .map(
                            |(index, (name, decorators, _))| crate::store::PendingSymbol {
                                name: (*name).into(),
                                kind: "function".into(),
                                line_start: index as u32 + 1,
                                line_end: index as u32 + 1,
                                signature: None,
                                parent_index: None,
                                decorators: decorators.map(String::from),
                            },
                        )
                        .collect(),
                    edges: Vec::new(),
                })
                .unwrap();
        }
        for (name, decorators, expected) in cases {
            assert_eq!(
                test_symbol(&mk_sym(name, "function", "src/lib.rs", 1, decorators)),
                expected,
                "{name}"
            );
        }
        let rows = store
            .test_symbols_in_components(&["src".into()], 501)
            .unwrap();
        assert_eq!(rows.len(), 8);
        assert!(rows
            .iter()
            .all(|symbol| symbol.file_path == "src/lib.rs" && test_symbol(symbol)));
        assert_eq!(
            rows.iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<BTreeSet<_>>(),
            cases
                .iter()
                .filter(|(_, _, expected)| *expected)
                .map(|(name, _, _)| *name)
                .collect::<BTreeSet<_>>()
        );
        let root_rows = store
            .test_symbols_in_components(&[".".into()], 501)
            .unwrap();
        assert_eq!(root_rows.len(), 8);
        assert!(root_rows.iter().all(|symbol| symbol.file_path == "lib.rs"));
    }

    #[test]
    fn inline_tests_survive_component_prefiltering_before_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(directory.path().join("graph.db")).unwrap();
        for (file, name, decorators, count) in [
            ("src/a.rs", "test_helper", None, 501),
            ("src/z.rs", "checks_value", Some(",test,"), 1),
        ] {
            store
                .commit_file(crate::store::PendingFile {
                    path: file.into(),
                    mtime: 1,
                    content_sha256: String::new(),
                    language: "rust".into(),
                    symbols: (0..count)
                        .map(|index| crate::store::PendingSymbol {
                            name: format!("{name}_{index}"),
                            kind: "function".into(),
                            line_start: index + 1,
                            line_end: index + 1,
                            signature: None,
                            parent_index: None,
                            decorators: decorators.map(String::from),
                        })
                        .collect(),
                    edges: Vec::new(),
                })
                .unwrap();
        }
        let rows = store
            .test_symbols_in_components(&["src".into()], 1)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "checks_value_0");
        assert!(test_symbol(&rows[0]));
    }

    #[test]
    fn impact_collection_exact_limit_is_not_truncated() {
        let exact = bounded_collection(vec![1, 2, 3], 3, "top_limit");
        assert!(!exact.truncated);
        assert_eq!(exact.total, Some(3));
        assert_eq!(exact.truncation_reason, None);
        let overflow = bounded_collection(vec![1, 2, 3, 4], 3, "top_limit");
        assert!(overflow.truncated);
        assert_eq!(overflow.returned, 3);
    }

    #[test]
    fn test_candidate_precedence_merges_evidence_deterministically() {
        let root = impact_repo(
            "precedence",
            &[
                ("src/app.py", "def target():\n    return 1\n"),
                (
                    "src/test_impact.py",
                    "from src.app import target\n\ndef test_direct():\n    return target()\n",
                ),
            ],
        );
        write_impact_file(&root, "src/app.py", "def target():\n    return 2\n");
        write_impact_file(
            &root,
            "src/test_impact.py",
            "from src.app import target\n\ndef test_direct():\n    assert target() == 2\n    return target()\n",
        );
        let store = index_impact(&root, "precedence");
        let response = change_impact(&store, &root, "HEAD", 3, 100).unwrap();
        let candidate = response
            .tests
            .items
            .iter()
            .find(|test| test.symbol.name == "test_direct")
            .unwrap();
        assert_eq!(candidate.classification, "direct");
        assert_eq!(candidate.minimum_depth, Some(0));
        let kinds = candidate
            .evidence
            .iter()
            .map(|evidence| evidence.kind.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![
                "changed_test_symbol",
                "graph_seed",
                "same_component_test_filename"
            ]
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn every_indexable_extension_reports_a_known_language_and_precision() {
        let extensions = [
            "py", "pyi", "PY", "ts", "mts", "cts", "tsx", "js", "jsx", "mjs", "cjs", "vue", "rs",
            "cs", "go", "java", "php", "phtml", "c", "cc", "cpp", "CPP", "cxx", "h", "hpp", "hh",
            "hxx", "inl", "ipp", "tpp",
        ];
        for ext in extensions {
            let path = format!("src/file.{ext}");
            assert!(
                crate::indexer::extractor_for_path(std::path::Path::new(&path)).is_some(),
                "{ext}: no extractor, drop it from this list"
            );
            assert_ne!(
                lang_from_ext(ext),
                "unknown",
                "{ext} is indexed but lang_from_ext reports unknown"
            );
            let precision = lang_precision(&path);
            assert_ne!(
                precision.confidence, "unknown",
                "{ext} is indexed but lang_precision reports unknown"
            );
            assert!(
                !precision
                    .limitations
                    .contains(&"unsupported or unrecognized language"),
                "{ext} is indexed but carries the unsupported-language note"
            );
        }
    }

    #[test]
    fn disciplines_classify_only_what_a_path_can_establish() {
        let files: Vec<ChangedFile> = [
            "src/ui/Button.tsx",
            "src/ui/Card.vue",
            "src/ui/theme.scss",
            "src/ui/Button.test.tsx",
            "tests/checkout_spec.py",
            "src/server/queue_consumer.ts",
            "migrations/0007_add_index.sql",
        ]
        .into_iter()
        .map(|path| ChangedFile {
            path: path.to_string(),
            status: "M".to_string(),
        })
        .collect();

        let result = classify_disciplines(&files);
        let by_name = |name: &str| {
            result
                .detected
                .iter()
                .find(|signal| signal.name == name)
                .unwrap_or_else(|| panic!("{name} not detected"))
        };

        let frontend = by_name("frontend");
        assert_eq!(frontend.file_count, 4);
        assert!(frontend.files.contains(&"src/ui/Card.vue".to_string()));
        assert!(frontend.files.contains(&"src/ui/theme.scss".to_string()));

        // A test-named component file belongs to both sets, not to one.
        let qa = by_name("qa");
        assert!(qa.files.contains(&"src/ui/Button.test.tsx".to_string()));
        assert!(frontend
            .files
            .contains(&"src/ui/Button.test.tsx".to_string()));

        // A SQL file and a migrations directory are both unambiguous.
        let migration = by_name("migration");
        assert_eq!(migration.file_count, 1);
        assert!(migration
            .files
            .contains(&"migrations/0007_add_index.sql".to_string()));

        // A queue consumer is backend work that no path proves.
        assert_eq!(
            result.unclassified,
            vec!["src/server/queue_consumer.ts".to_string()]
        );
        assert_eq!(result.unclassified_omitted, None);
    }

    #[test]
    fn migration_covers_the_common_layouts_without_guessing() {
        let files: Vec<ChangedFile> = [
            "db/migrate/20240101_add_orders.rb",
            "prisma/migrations/0001_init/migration.sql",
            "app/db/migration/V3__add_index.sql",
            "src/orders/repository.ts",
        ]
        .into_iter()
        .map(|path| ChangedFile {
            path: path.to_string(),
            status: "M".to_string(),
        })
        .collect();

        let result = classify_disciplines(&files);
        let migration = result
            .detected
            .iter()
            .find(|signal| signal.name == "migration")
            .expect("migration not detected");
        assert_eq!(migration.file_count, 3);

        // A repository that talks to the database is not a migration.
        assert_eq!(
            result.unclassified,
            vec!["src/orders/repository.ts".to_string()]
        );
        assert_eq!(result.unclassified_omitted, None);
    }

    #[test]
    fn disciplines_are_absent_rather_than_empty_when_nothing_matches() {
        let files = vec![ChangedFile {
            path: "README.md".to_string(),
            status: "M".to_string(),
        }];
        let result = classify_disciplines(&files);
        assert!(result.detected.is_empty());
        assert_eq!(result.unclassified, vec!["README.md".to_string()]);
        assert_eq!(result.unclassified_omitted, None);
    }

    #[test]
    fn disciplines_report_omitted_unclassified_paths() {
        let files = (0..=DISCIPLINE_SAMPLE)
            .map(|index| ChangedFile {
                path: format!("src/backend/module_{index}.rs"),
                status: "M".to_string(),
            })
            .collect::<Vec<_>>();
        let result = classify_disciplines(&files);

        assert_eq!(result.unclassified.len(), DISCIPLINE_SAMPLE);
        assert_eq!(result.unclassified_omitted, Some(1));
    }
}
