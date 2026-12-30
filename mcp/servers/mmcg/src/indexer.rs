//! Multi-language code indexer.
//!
//! Each language is a [`LanguageExtractor`] in its own submodule. Dispatch here
//! walks the file tree, picks an extractor per extension, parses with tree-sitter
//! in parallel via rayon, and serializes writes through one SQLite connection.

use crate::bounded_fs::{
    inspect_absent_path, inspect_path_kind_with_capability, read_directory_names_with_capability,
    read_regular_file, read_regular_file_expected, read_regular_file_with_capability, AbsentPath,
    BoundedPathKind, BoundedReadError, ReadControl, RootCapability, StableFileIdentity,
};
use crate::store::{
    normalize_concept_documentation, IndexedCommit, PendingConceptCorpus,
    PendingConceptDocumentation, PendingFile, PendingSymbol, Store,
};
use ignore::{IncrementalIgnore, WalkBuilder};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tree_sitter::{Parser, Tree};

mod cpp;
mod csharp;
mod go;
mod java;
mod javascript;
mod php;
mod python;
mod rust_lang;
mod typescript;
mod vue;

pub use cpp::CppExtractor;
pub use csharp::CsharpExtractor;
pub use go::GoExtractor;
pub use java::JavaExtractor;
pub use javascript::JavascriptExtractor;
pub use php::PhpExtractor;
pub use python::PythonExtractor;
pub(crate) use rust_lang::source_has_test_attribute as rust_source_has_test_attribute;
pub use rust_lang::RustExtractor;
pub use typescript::TypescriptExtractor;
pub use vue::VueExtractor;

/// Semantic contract for the extractor output stored in SQLite. Bump this when
/// an extractor or grammar change can alter symbols, edges, ownership, or paths
/// without requiring a database schema migration.
pub const EXTRACTOR_CONTRACT_VERSION: &str = "mmcg-extractors-v14";
pub const EXTRACTOR_CONTRACT_META_KEY: &str = "extractor_contract_version";

/// Bind a persisted codegraph to the repository it was built from.
///
/// Every indexer run records `index_root`; consumers that combine a `Store`
/// with filesystem or Git state must validate that identity before trusting
/// symbol, caller, or history results. Without this check a perfectly healthy
/// database from another repository can satisfy verification claims.
pub fn validate_index_root(store: &Store, requested_root: &Path) -> Result<(), String> {
    let requested = requested_root
        .canonicalize()
        .map_err(|error| format!("cannot resolve repository root: {error}"))?;
    let stored = store
        .meta_value("index_root")
        .map_err(|error| format!("cannot read index root: {error}"))?
        .ok_or_else(|| "index has no repository identity; run `mastermind index .`".to_string())?;
    let stored = PathBuf::from(stored)
        .canonicalize()
        .map_err(|error| format!("cannot resolve stored index root: {error}"))?;
    if stored != requested {
        return Err(format!(
            "index belongs to `{}`, not `{}`; rebuild it for this repository or pass the correct --index",
            stored.display(),
            requested.display()
        ));
    }
    Ok(())
}

/// Hard bound for source reads. Generated artifacts with a source-looking
/// extension must not turn indexing into an unbounded allocation.
pub const MAX_INDEXABLE_FILE_SIZE: u64 = 5 * 1024 * 1024;
const SKIPPED_PATH_SAMPLE_LIMIT: usize = 20;
const BINARY_SNIFF_BYTES: u64 = 8 * 1024;
const GIT_TRACKED_PATH_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
pub(crate) const MAX_HISTORY_ARTIFACT_SIZE: u64 = 1024 * 1024;
const MAX_HISTORY_ENTRIES: usize = 5_000;
const MAX_HISTORY_AGGREGATE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_HISTORY_DIRECTORY_ENTRIES: usize = 50_000;
pub(crate) const PROJECT_DECISION_DIRS: [&str; 6] = [
    "docs/adr",
    "docs/adrs",
    "docs/decisions",
    "adr",
    "adrs",
    ".mastermind/decisions",
];
pub const AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT: usize = 100_000;
pub const AUTO_REFRESH_SOURCE_AGGREGATE_BYTES: u64 = 512 * 1024 * 1024;

/// Parsed files waiting for the single SQLite writer at once. This bounds peak
/// memory without changing the existing parallel-parse/single-writer model.
pub const PARSE_BATCH_SIZE: usize = 64;

const CONCEPT_DOCUMENTATION_RAW_MAX_BYTES: usize = 2 * 1024;
const CONCEPT_DOCUMENTATION_FILE_MAX_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RawConceptDocumentation {
    pub symbol_index: usize,
    pub text: String,
    pub size_limited: bool,
}

#[derive(Debug, Default)]
pub(super) struct DocumentationTextBuilder {
    text: String,
    size_limited: bool,
}

impl DocumentationTextBuilder {
    pub fn push_line(&mut self, line: &str) {
        if !self.text.is_empty() {
            self.push_fragment("\n");
        }
        self.push_fragment(line);
    }

    pub fn push_fragment(&mut self, fragment: &str) {
        let remaining = CONCEPT_DOCUMENTATION_RAW_MAX_BYTES.saturating_sub(self.text.len());
        if fragment.len() <= remaining {
            self.text.push_str(fragment);
            return;
        }
        let mut end = remaining;
        while end > 0 && !fragment.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&fragment[..end]);
        self.size_limited = true;
    }

    pub fn finish(self, symbol_index: usize) -> Option<RawConceptDocumentation> {
        (!self.text.trim().is_empty()).then_some(RawConceptDocumentation {
            symbol_index,
            text: self.text,
            size_limited: self.size_limited,
        })
    }
}

#[derive(Debug)]
struct IndexedPendingFile {
    pending: PendingFile,
    documentation: PendingConceptCorpus,
}

/// Per-language symbol/edge extractor.
///
/// Implementors receive a parsed tree plus source bytes and append symbols/edges
/// to a [`PendingFile`]. The synthetic module symbol is added at `module_index`
/// before `extract` runs — use it as parent for top-level calls and source of
/// import edges.
pub trait LanguageExtractor: Send + Sync {
    fn language(&self) -> tree_sitter::Language;
    fn name(&self) -> &'static str;
    fn extract(&self, tree: &Tree, source: &[u8], pending: &mut PendingFile, module_index: usize);
}

pub(crate) fn placeholder_documentation_value(value: &str) -> bool {
    let trimmed = value
        .trim()
        .trim_matches(|character: char| {
            matches!(character, '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}')
        })
        .to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.starts_with("${")
        || trimmed.starts_with("{{")
        || trimmed.starts_with('<')
        || trimmed == "example"
        || trimmed.starts_with("example_")
        || trimmed.starts_with("example-")
        || trimmed.starts_with("your_")
        || trimmed.starts_with("your-")
    {
        return true;
    }
    if matches!(
        trimmed.as_str(),
        "placeholder"
            | "redacted"
            | "changeme"
            | "change_me"
            | "change-me"
            | "dummy"
            | "fake"
            | "test"
            | "none"
            | "null"
            | "value"
            | "todo"
            | "secret_here"
            | "token_here"
            | "password_here"
            | "api_key_here"
    ) {
        return true;
    }
    trimmed
        .chars()
        .all(|character| matches!(character, 'x' | '*' | '-' | '_' | '.'))
}

fn assignment_key_like_secret(value: &str) -> bool {
    let trimmed = value
        .trim()
        .trim_start_matches(['-', '*', '+', '>', '`'])
        .trim()
        .trim_matches(|character: char| matches!(character, '"' | '\'' | '`'));
    if trimmed.is_empty() {
        return false;
    }
    let compact = trimmed
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    let has_internal_space = trimmed.chars().any(char::is_whitespace);
    !has_internal_space
        && (compact.ends_with("apikey")
            || compact.ends_with("secret")
            || compact.ends_with("token")
            || compact.ends_with("password"))
}

fn assigned_secret_like(line: &str) -> bool {
    for (index, separator) in line.char_indices() {
        if !matches!(separator, '=' | ':') {
            continue;
        }
        let left = &line[..index];
        let left = if separator == '=' {
            let trimmed = left.trim_end();
            let start = trimmed
                .char_indices()
                .rev()
                .find(|(_, character)| {
                    character.is_whitespace() || matches!(character, ',' | ';' | '(' | '{')
                })
                .map_or(0, |(position, character)| position + character.len_utf8());
            &trimmed[start..]
        } else {
            left
        };
        let mut right = line[index + separator.len_utf8()..].trim_start();
        if !assignment_key_like_secret(left) {
            continue;
        }
        right = right.trim_start_matches(['"', '\'', '`']);
        let end = right
            .find(|character: char| {
                character.is_whitespace()
                    || matches!(character, '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}')
            })
            .unwrap_or(right.len());
        if !placeholder_documentation_value(&right[..end]) {
            return true;
        }
    }
    false
}

fn bearer_authorization_like(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let mut search_start = 0usize;
    while let Some(relative) = lower[search_start..].find("authorization") {
        let authorization = search_start + relative;
        let before_ok = authorization == 0
            || !matches!(
                lower.as_bytes()[authorization - 1],
                b'a'..=b'z' | b'0'..=b'9' | b'_'
            );
        let mut rest = lower[authorization + "authorization".len()..].trim_start();
        if matches!(rest.as_bytes().first(), Some(b'"' | b'\'' | b'`')) {
            rest = rest[1..].trim_start();
        }
        if before_ok && (rest.starts_with(':') || rest.starts_with('=')) {
            rest = rest[1..].trim_start().trim_start_matches(['"', '\'', '`']);
            if let Some(value) = rest.strip_prefix("bearer") {
                if value.chars().next().is_some_and(char::is_whitespace) {
                    let value = value.trim_start();
                    let end = value
                        .find(|character: char| {
                            character.is_whitespace()
                                || matches!(
                                    character,
                                    '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}'
                                )
                        })
                        .unwrap_or(value.len());
                    if !placeholder_documentation_value(&value[..end]) {
                        return true;
                    }
                }
            }
        }
        search_start = authorization + "authorization".len();
    }
    false
}

fn aws_access_key_like(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20 {
        return false;
    }
    for start in 0..=bytes.len() - 20 {
        if !matches!(&bytes[start..start + 4], b"AKIA" | b"ASIA") {
            continue;
        }
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let end = start + 20;
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok
            && after_ok
            && bytes[start + 4..end]
                .iter()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

pub(crate) fn secret_like_documentation(value: &str) -> bool {
    credential_material_like(value) || value.lines().any(assigned_secret_like)
}

/// Private keys, AWS access keys and bearer headers. Unlike
/// `secret_like_documentation` it does not treat every `password:` line as
/// a credential, so prose such as `password: at least 12 characters` passes.
pub(crate) fn credential_material_like(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    (lower.contains("-----begin ") && lower.contains("private key-----"))
        || aws_access_key_like(value)
        || value.lines().any(bearer_authorization_like)
}

fn build_concept_documentation_corpus(
    language: &str,
    mut candidates: Vec<RawConceptDocumentation>,
) -> PendingConceptCorpus {
    let language_supported = crate::store::concept_documentation_language_supported(language);
    let mut corpus = PendingConceptCorpus {
        language_supported,
        ..PendingConceptCorpus::default()
    };
    if !language_supported {
        return corpus;
    }

    candidates.sort_by_key(|candidate| candidate.symbol_index);
    let mut documents = BTreeMap::<usize, String>::new();
    for candidate in candidates {
        if secret_like_documentation(&candidate.text) {
            corpus.secret_omitted = corpus.secret_omitted.saturating_add(1);
            continue;
        }
        let Some(normalized) = normalize_concept_documentation(&candidate.text) else {
            corpus.size_omitted = corpus.size_omitted.saturating_add(1);
            continue;
        };
        let mut size_limited = candidate.size_limited || normalized.truncated;
        if normalized.value.is_empty() {
            if size_limited {
                corpus.size_omitted = corpus.size_omitted.saturating_add(1);
            }
            continue;
        }
        let document = documents.entry(candidate.symbol_index).or_default();
        let mut seen_terms = document
            .split(' ')
            .filter(|term| !term.is_empty())
            .map(str::to_string)
            .collect::<HashSet<_>>();
        for term in normalized.value.split(' ') {
            if !seen_terms.insert(term.to_string()) {
                continue;
            }
            let separator = usize::from(!document.is_empty());
            if document
                .len()
                .saturating_add(separator)
                .saturating_add(term.len())
                > crate::store::CONCEPT_DOCUMENTATION_MAX_BYTES
            {
                size_limited = true;
                break;
            }
            if separator == 1 {
                document.push(' ');
            }
            document.push_str(term);
        }
        if size_limited {
            corpus.size_omitted = corpus.size_omitted.saturating_add(1);
        }
    }

    let mut aggregate_bytes = 0usize;
    for (symbol_index, documentation_search) in documents {
        if documentation_search.is_empty() {
            continue;
        }
        if aggregate_bytes.saturating_add(documentation_search.len())
            > CONCEPT_DOCUMENTATION_FILE_MAX_BYTES
        {
            corpus.size_omitted = corpus.size_omitted.saturating_add(1);
            continue;
        }
        aggregate_bytes += documentation_search.len();
        corpus.documents.push(PendingConceptDocumentation {
            symbol_index,
            documentation_search,
        });
    }
    corpus
}

/// Map a file extension to a language extractor.
pub fn extractor_for_path(path: &Path) -> Option<Box<dyn LanguageExtractor>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "py" | "pyi" => Some(Box::new(PythonExtractor)),
        // `.mts` and `.cts` are ES-module and CommonJS TypeScript. Neither
        // allows JSX, so both use the plain TypeScript grammar.
        "ts" | "mts" | "cts" | "tsx" => Some(Box::new(TypescriptExtractor::new(ext == "tsx"))),
        "js" | "jsx" | "mjs" | "cjs" => Some(Box::new(JavascriptExtractor)),
        "rs" => Some(Box::new(RustExtractor)),
        "cs" => Some(Box::new(CsharpExtractor)),
        "go" => Some(Box::new(GoExtractor)),
        "java" => Some(Box::new(JavaExtractor)),
        "php" | "phtml" => Some(Box::new(PhpExtractor)),
        "vue" => Some(Box::new(VueExtractor)),
        // C / C++ share one tree-sitter-cpp grammar — OK since C is mostly a C++
        // subset; rare C-only keyword identifiers (e.g. `new` as a var) may
        // mis-parse — see cpp.rs precision disclaimer.
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "tpp" => {
            Some(Box::new(CppExtractor))
        }
        _ => None,
    }
}

/// Directory names skipped during the walk.
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".mastermind",
    ".venv",
    "venv",
    "__pycache__",
    "node_modules",
    "target",
    "dist",
    "build",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".next",
    ".turbo",
    ".cache",
];

#[derive(Debug, Default, Clone)]
pub struct IndexStats {
    /// Files seen during the walk (including ones with no extractor).
    pub files_scanned: u32,
    /// Files parsed and committed (re-indexed this run).
    pub files_indexed: u32,
    /// Files that failed to read, parse or commit, including unindexable ones.
    pub files_failed: u32,
    /// Bounded deterministic sample of sources that failed to index.
    pub failed_sources: Vec<FailedSource>,
    /// Failed source paths that are not regular files, such as symlinks. They
    /// never index, so they do not keep extractor and concept contracts dirty.
    pub files_unindexable: u32,
    /// Bounded deterministic sample of unindexable source paths.
    pub unindexable_paths: Vec<String>,
    /// Unsupported extensions — skipped before parsing.
    pub files_skipped: u32,
    /// Bounded deterministic sample of unsupported-extension paths.
    pub skipped_paths: Vec<String>,
    /// Git submodules, skipped because their files belong to another repository.
    pub files_skipped_submodule: u32,
    /// Bounded deterministic sample of skipped submodule paths.
    pub skipped_submodule_paths: Vec<String>,
    /// Supported files rejected because their content appears binary.
    pub files_skipped_binary: u32,
    /// Bounded deterministic sample of binary-classified source paths.
    pub skipped_binary_paths: Vec<String>,
    /// Supported files rejected because they exceed [`MAX_INDEXABLE_FILE_SIZE`].
    pub files_skipped_too_large: u32,
    /// Bounded deterministic sample of oversized source paths.
    pub skipped_too_large_paths: Vec<String>,
    /// Indexable files whose filesystem mtime exactly matches the stored value —
    /// skipped without parsing.
    pub files_unchanged: u32,
    /// In the index but gone from disk — purged.
    pub files_purged: u32,
    pub symbols_total: u32,
    pub edges_total: u32,
    pub by_language: std::collections::BTreeMap<String, u32>,
    /// Canonical task specs admitted into the unified project-history corpus.
    pub task_specs_indexed: u32,
    /// Durable Markdown artifacts in the rebuildable project-history corpus.
    pub history_entries_indexed: u32,
    /// Existing history artifacts rejected by admission checks or unreadable.
    pub history_entries_skipped: u32,
    /// True when the 5,000-artifact work limit omitted candidate files.
    pub history_entries_truncated: bool,
    /// True when this run rebuilt an index made by an older extractor contract.
    pub extractor_contract_rebuilt: bool,
    /// Searchable symbol concepts present after the run; content is never logged.
    pub concept_rows_indexed: u32,
    /// Defensive orphan cleanup count. Foreign keys normally keep this at zero.
    pub concept_orphans_purged: u32,
    /// True when this run rebuilt an older concept-normalization contract.
    pub concept_contract_rebuilt: bool,
    /// Languages whose owned documentation contributes normalized concept terms.
    pub concept_documentation_supported_languages: String,
    /// Searchable documentation entries present after the run.
    pub concept_documentation_indexed: u32,
    /// Candidates omitted because they matched a credential pattern.
    pub concept_documentation_secret_omitted: u32,
    /// Candidates truncated or omitted by per-symbol/per-file size limits.
    pub concept_documentation_size_omitted: u32,
    /// Indexed source files whose language has no documentation collector.
    pub concept_documentation_unsupported_language_files: u32,
    pub duration_ms: u128,
}

impl IndexStats {
    /// Every source that can index did. An unindexable path, such as a
    /// symlink, is a property of the tree, not of this run: it is reported,
    /// but never keeps contracts dirty or the index stale.
    pub(crate) fn complete(&self) -> bool {
        self.files_failed == self.files_unindexable
    }
}

/// Failed sources as `path (reason)`, safe to print to a terminal.
pub fn failed_sources_summary(sources: &[FailedSource]) -> String {
    let summary = sources
        .iter()
        .map(|source| format!("{} ({})", source.path, source.reason))
        .collect::<Vec<_>>()
        .join(", ");
    crate::terminal::escape(&summary)
}

/// A source that failed to index and the error that stopped it. The reason is
/// what makes a failure actionable: without it a rejected commit looks the same
/// as an unreadable file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailedSource {
    pub path: String,
    pub reason: String,
}

/// JSON list of the sources that kept the last finished index run incomplete.
/// Contracts stay unstamped while any source fails, so status reads this to
/// name the blocking file instead of reporting only an outdated contract.
const LAST_FAILED_SOURCES_META_KEY: &str = "last_index_failed_sources";

pub(crate) fn last_failed_sources(store: &Store) -> Result<Vec<FailedSource>, String> {
    match store.meta_value(LAST_FAILED_SOURCES_META_KEY) {
        Ok(None) => Ok(Vec::new()),
        Ok(Some(json)) => serde_json::from_str(&json)
            .map_err(|error| format!("cannot read last index failures: {error}")),
        Err(error) => Err(format!("cannot query last index failures: {error}")),
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ProjectHistoryIndexStats {
    pub indexed: u32,
    pub task_specs_indexed: u32,
    pub skipped: u32,
    pub truncated: bool,
}

pub struct Indexer {
    root: PathBuf,
    #[cfg(test)]
    after_file_commit: Option<Box<dyn Fn() + Send + Sync>>,
}

struct ProjectHistorySnapshot {
    entries: Vec<crate::store::ProjectHistoryEntry>,
    stats: ProjectHistoryIndexStats,
    inventory_token: String,
}

type HistoryCandidate = (PathBuf, &'static str);
type HistoryCandidateInventory = (Vec<HistoryCandidate>, bool);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectHistoryFreshness {
    Fresh,
    Stale,
    Incomplete,
    SnapshotChanged,
}

impl ProjectHistoryFreshness {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale => "stale",
            Self::Incomplete => "incomplete",
            Self::SnapshotChanged => "snapshot_changed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexLimits {
    source_candidates: Option<usize>,
    source_declared_bytes: Option<u64>,
}

impl IndexLimits {
    pub(crate) const MANUAL: Self = Self {
        source_candidates: None,
        source_declared_bytes: None,
    };

    pub(crate) const AUTO_REFRESH: Self = Self {
        source_candidates: Some(AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT),
        source_declared_bytes: Some(AUTO_REFRESH_SOURCE_AGGREGATE_BYTES),
    };

    /// Candidate and declared-byte caps, unbounded for manual indexing.
    pub(crate) fn source_caps(self) -> (usize, u64) {
        (
            self.source_candidates.unwrap_or(usize::MAX),
            self.source_declared_bytes.unwrap_or(u64::MAX),
        )
    }
}

impl Indexer {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            #[cfg(test)]
            after_file_commit: None,
        }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    #[cfg(test)]
    fn with_after_file_commit(mut self, callback: impl Fn() + Send + Sync + 'static) -> Self {
        self.after_file_commit = Some(Box::new(callback));
        self
    }

    fn bind_or_validate_index_root(&self, store: &Store) -> Result<(), IndexError> {
        let existing_root = store.meta_value("index_root").map_err(store_error)?;
        if existing_root.is_some() {
            return validate_index_root(store, &self.root).map_err(IndexError::Other);
        }

        if store.has_unbound_graph_data().map_err(store_error)? {
            return Err(IndexError::Other(
                "existing index has graph data but no repository identity; rebuild it in a new database"
                    .to_string(),
            ));
        }

        let canonical_root = self
            .root
            .canonicalize()
            .map_err(|error| IndexError::Io(error.to_string()))?;
        let canonical_root = canonical_root.to_str().ok_or_else(|| {
            IndexError::Other(
                "canonical repository root is not valid UTF-8; the index was not bound".to_string(),
            )
        })?;
        store
            .set_meta("index_root", canonical_root)
            .map_err(store_error)
    }

    /// Index everything reachable from `root`. Incremental by default — files whose
    /// filesystem mtime exactly matches the stored value are skipped. A timestamp
    /// change in either direction triggers parsing. `force_full=true` re-indexes
    /// regardless of mtime (e.g. after a schema change or to recover a corrupted index).
    ///
    /// Files in the index but gone from disk are purged at the end. Writes to `store`.
    pub fn index_all(&self, store: &mut Store, force_full: bool) -> Result<IndexStats, IndexError> {
        self.index_all_with_limits(store, force_full, IndexLimits::MANUAL)
    }

    pub(crate) fn index_all_with_limits(
        &self,
        store: &mut Store,
        force_full: bool,
        limits: IndexLimits,
    ) -> Result<IndexStats, IndexError> {
        let start = SystemTime::now();
        ensure_indexing_active(store)?;
        // Held to the end of the run: contract state read below must still be
        // true when this run stamps or purges anything.
        let _writer = store.lock_writer().map_err(store_error)?;
        self.bind_or_validate_index_root(store)?;
        store.ensure_concept_schema().map_err(store_error)?;
        let stored_extractor_contract = store
            .meta_value(EXTRACTOR_CONTRACT_META_KEY)
            .map_err(store_error)?;
        let extractor_contract_current =
            stored_extractor_contract.as_deref() == Some(EXTRACTOR_CONTRACT_VERSION);
        let concept_contract_current = store.concept_contract_current().map_err(store_error)?;
        let indexed_file_count = store.file_count().map_err(store_error)?;
        let extractor_contract_rebuild_required =
            !extractor_contract_current && indexed_file_count > 0;
        let concept_contract_rebuild_required = !concept_contract_current && indexed_file_count > 0;
        let force_full = force_full || !extractor_contract_current || !concept_contract_current;
        let contracts_need_finalization = force_full;
        if force_full {
            // A full rebuild can replace graph rows incrementally. Persist the
            // derived-corpus dirty marker before the first replacement so an
            // interruption can never leave a partial corpus stamped current.
            store.mark_concept_contract_dirty().map_err(store_error)?;
        }
        let root_capability = if limits == IndexLimits::MANUAL {
            None
        } else {
            Some(RootCapability::open(&self.root).map_err(index_error_from_read)?)
        };
        let manual_root;
        let inspection_root = match root_capability.as_ref() {
            Some(root) => root,
            None => {
                manual_root = RootCapability::open(&self.root).map_err(index_error_from_read)?;
                &manual_root
            }
        };

        // Until this run completes, the index is not the state of one commit.
        // Read the commit before the walk, so a file that changes during the
        // run still differs from it.
        store.clear_indexed_commit().map_err(store_error)?;
        let commit_before = self.worktree_commit(store)?;

        let inventory = {
            let interrupted = || store.work_interrupted();
            let control = ReadControl {
                deadline: store.request_deadline(),
                interrupted: Some(&interrupted),
            };
            match (root_capability.as_ref(), limits.source_candidates) {
                (Some(root), Some(limit)) => source_candidates_bounded(root, limit, control)?,
                _ => source_candidates(&self.root, control)?,
            }
        };
        ensure_indexing_active(store)?;
        if !inventory.unreadable_directories.is_empty() {
            inventory.ensure_covers(
                store
                    .indexed_paths()
                    .map_err(store_error)?
                    .iter()
                    .map(String::as_str),
            )?;
        }

        let mut stats = IndexStats {
            files_scanned: inventory.scanned(),
            files_skipped: inventory.other_files.count,
            skipped_paths: inventory.other_files.sample(),
            files_skipped_submodule: inventory.submodules.count,
            skipped_submodule_paths: inventory.submodules.sample(),
            ..Default::default()
        };
        let candidates = inventory.sources;

        let mut to_parse: Vec<PathBuf> = Vec::new();
        let mut current_paths: std::collections::HashSet<String> =
            std::collections::HashSet::with_capacity(candidates.len());
        let mut admitted_identities: HashMap<PathBuf, StableFileIdentity> = HashMap::new();
        let mut absent_candidates: Vec<(PathBuf, AbsentPath)> = Vec::new();
        let mut declared_source_bytes = 0_u64;

        for path in &candidates {
            ensure_indexing_active(store)?;
            let rel = repository_relative_path(&self.root, path)?;
            let interrupted = || store.work_interrupted();
            let control = ReadControl {
                deadline: store.request_deadline(),
                interrupted: Some(&interrupted),
            };
            let admission = match root_capability.as_ref() {
                Some(root) => source_admission_with_capability(root, path, control),
                None => source_admission_controlled(&self.root, path, control),
            };
            let admitted = match admission {
                Ok(admitted) => admitted,
                Err(IndexError::Skipped(IndexSkipReason::Binary)) => {
                    stats.files_skipped_binary += 1;
                    push_path_sample(&mut stats.skipped_binary_paths, &rel);
                    continue;
                }
                Err(IndexError::Skipped(IndexSkipReason::TooLarge { .. })) => {
                    stats.files_skipped_too_large += 1;
                    push_path_sample(&mut stats.skipped_too_large_paths, &rel);
                    continue;
                }
                Err(IndexError::Missing) => {
                    let absence = inspect_absent_path(inspection_root, path, control)
                        .map_err(index_error_from_read)?
                        .ok_or(IndexError::SnapshotChanged)?;
                    absent_candidates.push((path.clone(), absence));
                    continue;
                }
                Err(error @ (IndexError::Cancelled | IndexError::DeadlineExceeded))
                | Err(error @ IndexError::LimitExceeded { .. }) => return Err(error),
                Err(error) => {
                    stats.files_failed += 1;
                    push_failed_source(&mut stats.failed_sources, &rel, &error);
                    if is_unindexable_source(inspection_root, path, control) {
                        stats.files_unindexable += 1;
                        push_path_sample(&mut stats.unindexable_paths, &rel);
                    } else {
                        // A read error is not evidence of deletion. The old
                        // rows stay until the path indexes or disappears.
                        current_paths.insert(rel);
                    }
                    continue;
                }
            };
            declared_source_bytes = declared_source_bytes
                .checked_add(admitted.declared_len)
                .ok_or(IndexError::LimitExceeded {
                    dimension: "source_declared_bytes",
                    cap: limits.source_declared_bytes.unwrap_or(u64::MAX),
                })?;
            if limits
                .source_declared_bytes
                .is_some_and(|cap| declared_source_bytes > cap)
            {
                return Err(IndexError::LimitExceeded {
                    dimension: "source_declared_bytes",
                    cap: limits.source_declared_bytes.unwrap_or(u64::MAX),
                });
            }
            current_paths.insert(rel.clone());

            if !force_full {
                let fs_mtime = Some(admitted.modified_millis);

                if let (Some(fs_mt), Ok(Some(stored_mt))) = (fs_mtime, store.file_mtime(&rel)) {
                    if fs_mt == stored_mt {
                        stats.files_unchanged += 1;
                        continue;
                    }
                }
            }

            if limits != IndexLimits::MANUAL {
                admitted_identities.insert(path.clone(), admitted.identity);
            }
            to_parse.push(path.clone());
        }

        // Phases 3-4: parse a bounded batch in parallel, then commit it through
        // SQLite's single writer before parsing the next batch. The old all-at-once
        // collection retained every PendingFile until parsing the whole repository.
        for batch in to_parse.chunks(PARSE_BATCH_SIZE) {
            ensure_indexing_active(store)?;
            let parsed: Vec<(PathBuf, Result<IndexedPendingFile, IndexError>)> = if limits
                == IndexLimits::MANUAL
            {
                batch
                    .par_iter()
                    .filter_map(|path| {
                        let extractor = extractor_for_path(path)?;
                        Some((
                            path.clone(),
                            parse_one_with_concepts(path, &self.root, extractor.as_ref()),
                        ))
                    })
                    .collect()
            } else {
                batch
                    .iter()
                    .filter_map(|path| {
                        let extractor = extractor_for_path(path)?;
                        let interrupted = || store.work_interrupted();
                        let Some(expected_identity) = admitted_identities.get(path).copied() else {
                            return Some((path.clone(), Err(IndexError::SnapshotChanged)));
                        };
                        Some((
                            path.clone(),
                            parse_one_with_concepts_controlled(
                                path,
                                &self.root,
                                root_capability
                                    .as_ref()
                                    .expect("automatic refresh pins its root"),
                                expected_identity,
                                extractor.as_ref(),
                                ReadControl {
                                    deadline: store.request_deadline(),
                                    interrupted: Some(&interrupted),
                                },
                            ),
                        ))
                    })
                    .collect()
            };
            ensure_indexing_active(store)?;

            for (path, outcome) in parsed {
                ensure_indexing_active(store)?;
                let rel = repository_relative_path(&self.root, &path)?;
                match outcome {
                    Ok(mut indexed) => {
                        let left_out = crate::opaque_enums::leave_out_defined_elsewhere(
                            store,
                            &mut indexed.pending,
                            &mut indexed.documentation,
                        )
                        .map_err(store_error)?;
                        stats.symbols_total += indexed.pending.symbols.len() as u32;
                        stats.edges_total += indexed.pending.edges.len() as u32;
                        if let Some(lang) = guess_language_for(&indexed.pending.path) {
                            *stats.by_language.entry(lang.to_string()).or_insert(0) += 1;
                        }
                        match crate::opaque_enums::commit_recording(
                            store,
                            indexed.pending,
                            indexed.documentation,
                            left_out,
                        ) {
                            Ok(()) => {
                                stats.files_indexed += 1;
                                #[cfg(test)]
                                if let Some(callback) = &self.after_file_commit {
                                    callback();
                                }
                            }
                            Err(error) => {
                                let error = store_error(error);
                                if matches!(error, IndexError::Busy) {
                                    return Err(error);
                                }
                                stats.files_failed += 1;
                                push_failed_source(&mut stats.failed_sources, &rel, &error);
                            }
                        }
                    }
                    // Parsing checks the whole file, admission only a prefix.
                    Err(IndexError::Skipped(IndexSkipReason::Binary)) => {
                        current_paths.remove(&rel);
                        stats.files_skipped_binary += 1;
                        push_path_sample(&mut stats.skipped_binary_paths, &rel);
                    }
                    Err(IndexError::Skipped(IndexSkipReason::TooLarge { .. })) => {
                        current_paths.remove(&rel);
                        stats.files_skipped_too_large += 1;
                        push_path_sample(&mut stats.skipped_too_large_paths, &rel);
                    }
                    Err(error @ (IndexError::Cancelled | IndexError::DeadlineExceeded))
                    | Err(error @ IndexError::LimitExceeded { .. }) => return Err(error),
                    Err(error) => {
                        stats.files_failed += 1;
                        push_failed_source(&mut stats.failed_sources, &rel, &error);
                    }
                }
            }
        }

        // Only a full scan can distinguish a deleted file from an unvisited one.
        ensure_indexing_active(store)?;
        let indexed = store.indexed_paths().map_err(store_error)?;
        for path in indexed {
            ensure_indexing_active(store)?;
            if !current_paths.contains(&path) {
                store.purge_file(&path).map_err(store_error)?;
                stats.files_purged += 1;
            }
        }
        ensure_indexing_active(store)?;
        self.reconcile_opaque_enums_locked(store)?;

        ensure_indexing_active(store)?;
        let history = self.project_history_locked(store)?;
        stats.history_entries_indexed = history.indexed;
        stats.task_specs_indexed = history.task_specs_indexed;
        stats.history_entries_skipped = history.skipped;
        stats.history_entries_truncated = history.truncated;
        if !absent_candidates.is_empty() {
            let verification_root =
                RootCapability::open(&self.root).map_err(index_error_from_read)?;
            for (path, expected) in &absent_candidates {
                let interrupted = || store.work_interrupted();
                let observed = inspect_absent_path(
                    &verification_root,
                    path,
                    ReadControl {
                        deadline: store.request_deadline(),
                        interrupted: Some(&interrupted),
                    },
                )
                .map_err(index_error_from_read)?;
                if observed
                    .as_ref()
                    .is_none_or(|observed| !expected.matches(observed))
                {
                    return Err(IndexError::SnapshotChanged);
                }
            }
        }
        if stats.complete() && contracts_need_finalization {
            ensure_indexing_active(store)?;
            let finalized = store
                .finalize_index_contracts_current()
                .map_err(store_error)?;
            stats.concept_orphans_purged = finalized.orphans_purged;
            stats.concept_rows_indexed = finalized.rows;
            stats.extractor_contract_rebuilt = extractor_contract_rebuild_required;
            stats.concept_contract_rebuilt = concept_contract_rebuild_required;
        } else {
            stats.concept_orphans_purged = store.purge_orphan_concepts().map_err(store_error)?;
            stats.concept_rows_indexed = store.concept_count().map_err(store_error)?;
        }
        let documentation = store.concept_documentation_stats().map_err(store_error)?;
        stats.concept_documentation_supported_languages =
            crate::store::CONCEPT_DOCUMENTATION_SUPPORTED_LANGUAGES.to_string();
        stats.concept_documentation_indexed = documentation.indexed_documents;
        stats.concept_documentation_secret_omitted = documentation.secret_omitted;
        stats.concept_documentation_size_omitted = documentation.size_omitted;
        stats.concept_documentation_unsupported_language_files =
            documentation.unsupported_language_files;

        if stats.complete() {
            if let (Some(mut before), Some(after)) = (commit_before, self.worktree_commit(store)?) {
                // A commit made during the run leaves no single commit to
                // compare with, so nothing is recorded.
                if before.commit == after.commit {
                    before.changed_paths.extend(after.changed_paths);
                    store.set_indexed_commit(&before).map_err(store_error)?;
                }
            }
        }
        let blocking: Vec<&FailedSource> = stats
            .failed_sources
            .iter()
            .filter(|source| !stats.unindexable_paths.contains(&source.path))
            .collect();
        let blocking = serde_json::to_string(&blocking)
            .map_err(|error| IndexError::Other(error.to_string()))?;
        store
            .set_meta(LAST_FAILED_SOURCES_META_KEY, &blocking)
            .map_err(store_error)?;
        stats.duration_ms = start.elapsed().map(|d| d.as_millis()).unwrap_or(0);
        Ok(stats)
    }

    /// Rebuild the derived search corpus for durable project-history artifacts.
    /// Only known workflow files are admitted; arbitrary task scratch files and
    /// symlinks are excluded. The Markdown files remain the source of truth.
    pub fn index_project_history(
        &self,
        store: &mut Store,
    ) -> Result<ProjectHistoryIndexStats, IndexError> {
        ensure_indexing_active(store)?;
        let _writer = store.lock_writer().map_err(store_error)?;
        self.project_history_locked(store)
    }

    fn project_history_locked(
        &self,
        store: &mut Store,
    ) -> Result<ProjectHistoryIndexStats, IndexError> {
        self.bind_or_validate_index_root(store)?;
        let snapshot = {
            let interrupted = || store.work_interrupted();
            self.project_history_snapshot(ReadControl {
                deadline: store.request_deadline(),
                interrupted: Some(&interrupted),
            })?
        };
        ensure_indexing_active(store)?;
        store
            .replace_project_history_snapshot(
                &snapshot.entries,
                snapshot.stats.skipped,
                snapshot.stats.truncated,
                &snapshot.inventory_token,
            )
            .map_err(store_error)?;
        Ok(snapshot.stats)
    }

    pub(crate) fn project_history_freshness(
        &self,
        store: &Store,
    ) -> Result<ProjectHistoryFreshness, IndexError> {
        self.live_project_history_inventory(store)
            .map(|(_, freshness)| freshness)
    }

    pub(crate) fn project_history_freshness_controlled(
        &self,
        store: &Store,
        control: ReadControl<'_>,
    ) -> Result<ProjectHistoryFreshness, IndexError> {
        self.live_project_history_inventory_controlled(store, control)
            .map(|(_, freshness)| freshness)
    }

    pub(crate) fn live_project_history_inventory(
        &self,
        store: &Store,
    ) -> Result<(String, ProjectHistoryFreshness), IndexError> {
        let interrupted = || store.work_interrupted();
        self.live_project_history_inventory_controlled(
            store,
            ReadControl {
                deadline: store.request_deadline(),
                interrupted: Some(&interrupted),
            },
        )
    }

    fn live_project_history_inventory_controlled(
        &self,
        store: &Store,
        control: ReadControl<'_>,
    ) -> Result<(String, ProjectHistoryFreshness), IndexError> {
        let snapshot = match self.project_history_snapshot(control) {
            Ok(snapshot) => snapshot,
            Err(IndexError::SnapshotChanged) => {
                return Ok((String::new(), ProjectHistoryFreshness::SnapshotChanged))
            }
            Err(error) => return Err(error),
        };
        let stored = store
            .meta_value("project_history_inventory_token")
            .map_err(store_error)?;
        let freshness = if stored.as_deref() != Some(snapshot.inventory_token.as_str()) {
            ProjectHistoryFreshness::Stale
        } else if snapshot.stats.skipped > 0 || snapshot.stats.truncated {
            ProjectHistoryFreshness::Incomplete
        } else {
            ProjectHistoryFreshness::Fresh
        };
        Ok((snapshot.inventory_token, freshness))
    }

    fn project_history_snapshot(
        &self,
        control: ReadControl<'_>,
    ) -> Result<ProjectHistorySnapshot, IndexError> {
        let root = RootCapability::open(&self.root).map_err(index_error_from_read)?;
        let first = self.project_history_snapshot_once(&root, control)?;
        control.check().map_err(index_error_from_read)?;
        let second = self.project_history_snapshot_once(&root, control)?;
        if first.inventory_token != second.inventory_token
            || first.stats.indexed != second.stats.indexed
            || first.stats.skipped != second.stats.skipped
            || first.stats.task_specs_indexed != second.stats.task_specs_indexed
            || first.stats.truncated != second.stats.truncated
        {
            return Err(IndexError::SnapshotChanged);
        }
        root.verify().map_err(index_error_from_read)?;
        Ok(second)
    }

    fn project_history_snapshot_once(
        &self,
        root: &RootCapability,
        control: ReadControl<'_>,
    ) -> Result<ProjectHistorySnapshot, IndexError> {
        let (mut candidates, mut truncated) = collect_project_history_candidates(root, control)?;
        candidates
            .sort_by(|left, right| (left.0.as_path(), left.1).cmp(&(right.0.as_path(), right.1)));
        candidates.dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);
        if candidates.len() > MAX_HISTORY_ENTRIES {
            truncated = true;
            candidates.truncate(MAX_HISTORY_ENTRIES);
        }

        let mut digest = Sha256::new();
        digest.update(b"mmcg-project-history-inventory-v1\0");
        let mut entries = Vec::new();
        let mut skipped = 0_u32;
        let mut aggregate_bytes = 0_u64;
        for (path, kind) in candidates {
            control.check().map_err(index_error_from_read)?;
            let relative = repository_relative_path(root.canonical_root(), &path)?;
            digest.update(relative.as_bytes());
            digest.update([0]);
            digest.update(kind.as_bytes());
            digest.update([0]);

            let inspected = match read_regular_file_with_capability(
                root,
                &path,
                MAX_HISTORY_ARTIFACT_SIZE,
                0,
                control,
            ) {
                Ok(file) => file,
                Err(BoundedReadError::Interrupted) => return Err(IndexError::Cancelled),
                Err(BoundedReadError::DeadlineExceeded) => {
                    return Err(IndexError::DeadlineExceeded)
                }
                Err(BoundedReadError::SnapshotChanged) => return Err(IndexError::SnapshotChanged),
                Err(error) => {
                    skipped = skipped.saturating_add(1);
                    digest.update(history_error_class(&error));
                    digest.update([0]);
                    continue;
                }
            };
            let Some(next_aggregate) = aggregate_bytes.checked_add(inspected.declared_len) else {
                truncated = true;
                digest.update(b"aggregate_overflow\0");
                continue;
            };
            if next_aggregate > MAX_HISTORY_AGGREGATE_BYTES {
                truncated = true;
                digest.update(b"aggregate_omitted\0");
                continue;
            }
            let read = match read_regular_file_expected(
                root,
                &path,
                MAX_HISTORY_ARTIFACT_SIZE,
                MAX_HISTORY_ARTIFACT_SIZE,
                control,
                Some(inspected.identity),
            ) {
                Ok(file) => file,
                Err(BoundedReadError::Interrupted) => return Err(IndexError::Cancelled),
                Err(BoundedReadError::DeadlineExceeded) => {
                    return Err(IndexError::DeadlineExceeded)
                }
                Err(BoundedReadError::SnapshotChanged) => return Err(IndexError::SnapshotChanged),
                Err(error) => {
                    skipped = skipped.saturating_add(1);
                    digest.update(history_error_class(&error));
                    digest.update([0]);
                    continue;
                }
            };
            let content_digest = Sha256::digest(&read.bytes);
            digest.update(read.declared_len.to_le_bytes());
            digest.update(content_digest);
            digest.update([0]);
            let body = match String::from_utf8(read.bytes) {
                Ok(body) => body,
                Err(_) => {
                    skipped = skipped.saturating_add(1);
                    digest.update(b"invalid_utf8\0");
                    continue;
                }
            };
            if kind == "documentation" && secret_like_documentation(&body) {
                skipped = skipped.saturating_add(1);
                digest.update(b"secret_like_documentation_omitted\0");
                continue;
            }
            aggregate_bytes = next_aggregate;
            let fallback = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or(kind);
            let title = extract_spec_title(&body, fallback);
            entries.push(crate::store::ProjectHistoryEntry {
                path: relative,
                kind: kind.to_string(),
                title,
                body,
            });
        }
        digest.update(skipped.to_le_bytes());
        digest.update([u8::from(truncated)]);
        digest.update(aggregate_bytes.to_le_bytes());
        let stats = ProjectHistoryIndexStats {
            indexed: entries.len() as u32,
            task_specs_indexed: entries
                .iter()
                .filter(|entry| entry.kind == "task_spec")
                .count() as u32,
            skipped,
            truncated,
        };
        Ok(ProjectHistorySnapshot {
            entries,
            stats,
            inventory_token: crate::hex::encode(&digest.finalize()),
        })
    }

    /// `HEAD` and the indexable paths that differ from it now, staged,
    /// unstaged or untracked. `None` when the root is not the top of a Git
    /// worktree, `HEAD` has no commit, or the list is incomplete. `impact`
    /// only accepts an index bound to the repository top.
    fn worktree_commit(&self, store: &Store) -> Result<Option<IndexedCommit>, IndexError> {
        let Ok(root) = self.root.canonicalize() else {
            return Ok(None);
        };
        if root.join(".git").symlink_metadata().is_err() {
            return Ok(None);
        }
        let interrupted = || store.work_interrupted();
        let control = ReadControl {
            deadline: store.request_deadline(),
            interrupted: Some(&interrupted),
        };
        let commit =
            match crate::git::resolve_head_controlled(&root, control.deadline, control.interrupted)
            {
                Ok(commit) => commit,
                Err(error @ crate::git::WorkingTreeDiffError::GitTimeout) => {
                    return Err(git_inventory_error(error, control))
                }
                Err(_) => return Ok(None),
            };
        let files = match crate::git::complete_worktree_paths_controlled(
            &root,
            &commit,
            None,
            control.deadline,
            control.interrupted,
        ) {
            Ok(Some(files)) => files,
            Err(error @ crate::git::WorkingTreeDiffError::GitTimeout) => {
                return Err(git_inventory_error(error, control))
            }
            Ok(None) | Err(_) => return Ok(None),
        };
        let changed_paths: BTreeSet<String> = files
            .into_iter()
            .map(|file| file.path)
            .filter(|path| extractor_for_path(Path::new(path)).is_some())
            .collect();
        if changed_paths.len() > crate::store::INDEXED_CHANGED_PATH_LIMIT {
            return Ok(None);
        }
        Ok(Some(IndexedCommit {
            commit,
            changed_paths,
        }))
    }

    /// Re-index a single file. Used by the watcher.
    /// A source that is now binary or too large leaves the index and the
    /// skip reason is returned.
    pub fn index_one(&self, store: &mut Store, path: &Path) -> Result<(), IndexError> {
        ensure_indexing_active(store)?;
        let extractor = extractor_for_path(path)
            .ok_or_else(|| IndexError::Parse(format!("no extractor for {path:?}")))?;
        // Parse under the lock, so a write that waited for another writer
        // never commits content older than what that writer stored.
        let _writer = store.lock_writer().map_err(store_error)?;
        let parsed = parse_one_with_concepts(path, &self.root, extractor.as_ref());
        ensure_indexing_active(store)?;
        let outcome = match parsed {
            Ok(indexed) => self.commit_leaving_out_opaque_enums(store, indexed),
            Err(skipped @ IndexError::Skipped(_)) => {
                store
                    .purge_file(&repository_relative_path(&self.root, path)?)
                    .map_err(store_error)?;
                Err(skipped)
            }
            Err(error) => return Err(error),
        };
        self.reconcile_opaque_enums_locked(store)?;
        outcome
    }

    /// Bring every C/C++ opaque enum row in line with the definitions in
    /// other files. The watcher calls this after it purges a file.
    pub fn reconcile_opaque_enums(&self, store: &mut Store) -> Result<(), IndexError> {
        ensure_indexing_active(store)?;
        let _writer = store.lock_writer().map_err(store_error)?;
        self.reconcile_opaque_enums_locked(store)
    }

    /// Parse again each file whose opaque enum rows no longer match the
    /// definitions in other files. Parsing applies the rule, so one pass is
    /// enough: it changes only opaque rows, never a definition. A file that
    /// fails to parse keeps its rows until the next index.
    fn reconcile_opaque_enums_locked(&self, store: &mut Store) -> Result<(), IndexError> {
        for rel in crate::opaque_enums::files_to_reindex(store).map_err(store_error)? {
            ensure_indexing_active(store)?;
            let path = self.root.join(&rel);
            let Some(extractor) = extractor_for_path(&path) else {
                continue;
            };
            match parse_one_with_concepts(&path, &self.root, extractor.as_ref()) {
                Ok(indexed) => match self.commit_leaving_out_opaque_enums(store, indexed) {
                    Ok(()) => {}
                    Err(IndexError::Busy) => return Err(IndexError::Busy),
                    Err(_) => {}
                },
                Err(error @ (IndexError::Cancelled | IndexError::DeadlineExceeded))
                | Err(error @ IndexError::LimitExceeded { .. }) => return Err(error),
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn commit_leaving_out_opaque_enums(
        &self,
        store: &mut Store,
        mut indexed: IndexedPendingFile,
    ) -> Result<(), IndexError> {
        let left_out = crate::opaque_enums::leave_out_defined_elsewhere(
            store,
            &mut indexed.pending,
            &mut indexed.documentation,
        )
        .map_err(store_error)?;
        crate::opaque_enums::commit_recording(
            store,
            indexed.pending,
            indexed.documentation,
            left_out,
        )
        .map_err(store_error)
    }
}

fn history_error_class(error: &BoundedReadError) -> &'static [u8] {
    match error {
        BoundedReadError::InvalidPath => b"invalid_path",
        BoundedReadError::OutsideRoot => b"outside_root",
        BoundedReadError::NotRegular => b"not_regular",
        BoundedReadError::TooLarge { .. } => b"too_large",
        BoundedReadError::SnapshotChanged => b"snapshot_changed",
        BoundedReadError::Interrupted => b"cancelled",
        BoundedReadError::DeadlineExceeded => b"deadline",
        BoundedReadError::Io(_) => b"io",
    }
}

fn history_directory_names(
    root: &RootCapability,
    directory: &Path,
    remaining_entries: usize,
    control: ReadControl<'_>,
) -> Result<Option<Vec<std::ffi::OsString>>, IndexError> {
    match read_directory_names_with_capability(root, directory, remaining_entries, control) {
        Ok(names) => Ok(Some(names)),
        Err(BoundedReadError::Interrupted) => Err(IndexError::Cancelled),
        Err(BoundedReadError::DeadlineExceeded) => Err(IndexError::DeadlineExceeded),
        Err(BoundedReadError::SnapshotChanged) => Err(IndexError::SnapshotChanged),
        Err(BoundedReadError::TooLarge { .. }) => Ok(None),
        Err(_) => Ok(None),
    }
}

fn history_path_kind(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<Option<BoundedPathKind>, IndexError> {
    match inspect_path_kind_with_capability(root, path, control) {
        Ok(kind) => Ok(Some(kind)),
        Err(BoundedReadError::Interrupted) => Err(IndexError::Cancelled),
        Err(BoundedReadError::DeadlineExceeded) => Err(IndexError::DeadlineExceeded),
        Err(BoundedReadError::SnapshotChanged) => Err(IndexError::SnapshotChanged),
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(_) => Ok(Some(BoundedPathKind::Other)),
    }
}

fn add_history_candidate(
    root: &RootCapability,
    candidates: &mut Vec<HistoryCandidate>,
    path: PathBuf,
    kind: &'static str,
    control: ReadControl<'_>,
) -> Result<(), IndexError> {
    if history_path_kind(root, &path, control)? == Some(BoundedPathKind::RegularFile) {
        candidates.push((path, kind));
    }
    Ok(())
}

fn collect_project_history_candidates(
    root: &RootCapability,
    control: ReadControl<'_>,
) -> Result<HistoryCandidateInventory, IndexError> {
    let root_path = root.canonical_root();
    let mut candidates = Vec::new();
    let mut truncated = false;
    let mut directory_entries = 0usize;

    add_history_candidate(
        root,
        &mut candidates,
        root_path.join("CONTEXT.md"),
        "context",
        control,
    )?;
    match history_directory_names(
        root,
        root_path,
        MAX_HISTORY_DIRECTORY_ENTRIES.saturating_sub(directory_entries),
        control,
    )? {
        Some(names) => {
            directory_entries = directory_entries.saturating_add(names.len());
            for name in names {
                control.check().map_err(index_error_from_read)?;
                let Some(name) = name.to_str() else { continue };
                if name.starts_with("CONTEXT-archive-") && name.ends_with(".md") {
                    add_history_candidate(
                        root,
                        &mut candidates,
                        root_path.join(name),
                        "context",
                        control,
                    )?;
                }
            }
        }
        None => truncated = true,
    }

    let tasks_dir = root_path.join(".mastermind").join("tasks");
    add_history_candidate(
        root,
        &mut candidates,
        tasks_dir.join("_lessons.md"),
        "lesson",
        control,
    )?;
    if history_path_kind(root, &tasks_dir, control)? == Some(BoundedPathKind::Directory) {
        match history_directory_names(
            root,
            &tasks_dir,
            MAX_HISTORY_DIRECTORY_ENTRIES.saturating_sub(directory_entries),
            control,
        )? {
            Some(names) => {
                directory_entries = directory_entries.saturating_add(names.len());
                for name in names {
                    control.check().map_err(index_error_from_read)?;
                    let Some(name) = name.to_str() else { continue };
                    if !crate::task_scaffold::is_task_directory_entry(name) {
                        continue;
                    }
                    let path = tasks_dir.join(name);
                    if history_path_kind(root, &path, control)? != Some(BoundedPathKind::Directory)
                    {
                        continue;
                    }
                    add_history_candidate(
                        root,
                        &mut candidates,
                        path.join("spec.md"),
                        "task_spec",
                        control,
                    )?;
                    add_history_candidate(
                        root,
                        &mut candidates,
                        path.join("executor-report.md"),
                        "executor_report",
                        control,
                    )?;
                    add_history_candidate(
                        root,
                        &mut candidates,
                        path.join("audit.md"),
                        "audit",
                        control,
                    )?;
                    // Tasks created before 0.39 can keep release notes beside the spec.
                    add_history_candidate(
                        root,
                        &mut candidates,
                        path.join("release-notes.md"),
                        "release_notes",
                        control,
                    )?;
                }
            }
            None => truncated = true,
        }
    }

    let releases_dir = root_path.join(".mastermind").join("releases");
    if history_path_kind(root, &releases_dir, control)? == Some(BoundedPathKind::Directory) {
        match history_directory_names(
            root,
            &releases_dir,
            MAX_HISTORY_DIRECTORY_ENTRIES.saturating_sub(directory_entries),
            control,
        )? {
            Some(names) => {
                directory_entries = directory_entries.saturating_add(names.len());
                for name in names {
                    control.check().map_err(index_error_from_read)?;
                    let path = releases_dir.join(name);
                    if path
                        .extension()
                        .and_then(|value| value.to_str())
                        .is_some_and(|value| value.eq_ignore_ascii_case("md"))
                    {
                        add_history_candidate(
                            root,
                            &mut candidates,
                            path,
                            "release_notes",
                            control,
                        )?;
                    }
                }
            }
            None => truncated = true,
        }
        let noncanonical_dir = releases_dir.join(".noncanonical");
        if history_path_kind(root, &noncanonical_dir, control)? == Some(BoundedPathKind::Directory)
        {
            match history_directory_names(
                root,
                &noncanonical_dir,
                MAX_HISTORY_DIRECTORY_ENTRIES.saturating_sub(directory_entries),
                control,
            )? {
                Some(names) => {
                    directory_entries = directory_entries.saturating_add(names.len());
                    for name in names {
                        control.check().map_err(index_error_from_read)?;
                        let path = noncanonical_dir.join(name);
                        if path
                            .extension()
                            .and_then(|value| value.to_str())
                            .is_some_and(|value| value.eq_ignore_ascii_case("md"))
                        {
                            add_history_candidate(
                                root,
                                &mut candidates,
                                path,
                                "release_notes",
                                control,
                            )?;
                        }
                    }
                }
                None => truncated = true,
            }
        }
    }

    let mut decision_roots = PROJECT_DECISION_DIRS.map(|relative| root_path.join(relative));
    decision_roots.sort();
    let mut pending = decision_roots.to_vec();
    let mut visited_directories = 0usize;
    while let Some(directory) = pending.pop() {
        control.check().map_err(index_error_from_read)?;
        if candidates.len() > MAX_HISTORY_ENTRIES
            || visited_directories >= MAX_HISTORY_ENTRIES
            || directory_entries >= MAX_HISTORY_DIRECTORY_ENTRIES
        {
            truncated = true;
            break;
        }
        let exists = history_path_kind(root, &directory, control)?;
        if exists != Some(BoundedPathKind::Directory) {
            continue;
        }
        let Some(names) = history_directory_names(
            root,
            &directory,
            MAX_HISTORY_DIRECTORY_ENTRIES.saturating_sub(directory_entries),
            control,
        )?
        else {
            truncated = true;
            continue;
        };
        visited_directories = visited_directories.saturating_add(1);
        directory_entries = directory_entries.saturating_add(names.len());
        let mut child_directories = Vec::new();
        for name in names {
            let path = directory.join(name);
            let kind = history_path_kind(root, &path, control)?;
            if kind == Some(BoundedPathKind::Directory) {
                child_directories.push(path);
            } else if kind == Some(BoundedPathKind::RegularFile)
                && path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|value| value.eq_ignore_ascii_case("md"))
            {
                candidates.push((path, "architecture_decision"));
            }
        }
        child_directories.sort();
        child_directories.reverse();
        pending.extend(child_directories);
    }
    add_history_candidate(
        root,
        &mut candidates,
        root_path.join("README.md"),
        "documentation",
        control,
    )?;
    let mut known: BTreeSet<PathBuf> = candidates.iter().map(|(path, _)| path.clone()).collect();
    let mut pending = vec![root_path.join("docs")];
    let mut visited = 0usize;
    while let Some(directory) = pending.pop() {
        control.check().map_err(index_error_from_read)?;
        if candidates.len() >= MAX_HISTORY_ENTRIES
            || visited >= MAX_HISTORY_ENTRIES
            || directory_entries >= MAX_HISTORY_DIRECTORY_ENTRIES
        {
            truncated = true;
            break;
        }
        if history_path_kind(root, &directory, control)? != Some(BoundedPathKind::Directory) {
            continue;
        }
        let Some(names) = history_directory_names(
            root,
            &directory,
            MAX_HISTORY_DIRECTORY_ENTRIES.saturating_sub(directory_entries),
            control,
        )?
        else {
            truncated = true;
            continue;
        };
        visited += 1;
        directory_entries = directory_entries.saturating_add(names.len());
        let mut child_directories = Vec::new();
        for name in names {
            let Some(label) = name.to_str() else { continue };
            if label.starts_with('.')
                || is_skipped_dir(label)
                || matches!(label, "vendor" | "vendored" | "generated" | "_generated")
            {
                continue;
            }
            let path = directory.join(name);
            match history_path_kind(root, &path, control)? {
                Some(BoundedPathKind::Directory) => child_directories.push(path),
                Some(BoundedPathKind::RegularFile)
                    if path
                        .extension()
                        .and_then(|value| value.to_str())
                        .is_some_and(|value| value.eq_ignore_ascii_case("md"))
                        && known.insert(path.clone()) =>
                {
                    candidates.push((path, "documentation"));
                }
                _ => {}
            }
        }
        child_directories.sort();
        child_directories.reverse();
        pending.extend(child_directories);
    }
    Ok((candidates, truncated))
}

fn push_path_sample(samples: &mut Vec<String>, path: &str) {
    if samples.len() < SKIPPED_PATH_SAMPLE_LIMIT && !samples.iter().any(|item| item == path) {
        samples.push(path.to_string());
    }
}

fn push_failed_source(samples: &mut Vec<FailedSource>, path: &str, error: &IndexError) {
    if samples.len() < SKIPPED_PATH_SAMPLE_LIMIT && !samples.iter().any(|item| item.path == path) {
        samples.push(FailedSource {
            path: path.to_string(),
            reason: error.to_string(),
        });
    }
}

pub(crate) fn is_skipped_dir(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
}

pub(crate) fn has_skipped_component(path: &Path) -> bool {
    path.components()
        .any(|component| is_skipped_dir(component.as_os_str().to_str().unwrap_or("")))
}

pub(crate) fn repository_relative_path(root: &Path, path: &Path) -> Result<String, IndexError> {
    if let Ok(relative) = path.strip_prefix(root) {
        return crate::bounded_fs::normalize_repository_relative_path(relative)
            .map_err(index_error_from_read);
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|_| IndexError::SnapshotChanged)?;
    let relative = path
        .strip_prefix(canonical_root)
        .map_err(|_| IndexError::SnapshotChanged)?;
    crate::bounded_fs::normalize_repository_relative_path(relative).map_err(index_error_from_read)
}

fn git_relative_path(raw: &[u8]) -> Result<PathBuf, IndexError> {
    let raw = std::str::from_utf8(raw).map_err(|_| IndexError::SnapshotChanged)?;
    crate::bounded_fs::normalize_repository_relative_path(Path::new(raw))
        .map(PathBuf::from)
        .map_err(index_error_from_read)
}

fn unportable_non_source_git_path(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        // A non-UTF-8 name cannot be stored. Skip it unless its extension
        // names a supported language, which must fail instead of vanishing.
        let name = raw.rsplit(|byte| *byte == b'/').next().unwrap_or(raw);
        let extension = name
            .iter()
            .rposition(|byte| *byte == b'.')
            .filter(|dot| *dot > 0)
            .map(|dot| &name[dot + 1..]);
        return !extension
            .and_then(|extension| std::str::from_utf8(extension).ok())
            .is_some_and(|extension| {
                extractor_for_path(Path::new(&format!("source.{extension}"))).is_some()
            });
    };
    let path = Path::new(text);
    text.contains('\\')
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        && extractor_for_path(path).is_none()
}

/// Tracked files remain source-of-truth even when a later or overly broad
/// ignore rule matches them. Git itself applies ignore rules to untracked
/// discovery, not to entries already present in the index. The watcher uses
/// this with the walk rules, so a Git failure leaves it with the walk alone.
fn git_tracked_relative_paths(root: &Path) -> Vec<PathBuf> {
    tracked_relative_paths(root).unwrap_or_default()
}

/// Existing tracked files, bounded by the same subprocess timeout and output
/// cap used during indexing. Fail-closed readers such as Lens use the `Result`
/// to avoid treating an incomplete tracked-file inventory as fresh.
pub(crate) fn tracked_relative_paths(
    root: &Path,
) -> Result<Vec<PathBuf>, crate::git::WorkingTreeDiffError> {
    let output = crate::git::run_bounded_git_controlled(
        root,
        &["ls-files", "--cached", "-z", "--"],
        None,
        GIT_TRACKED_PATH_OUTPUT_LIMIT,
        None,
        None,
    )?;
    if !output.success {
        return Err(crate::git::WorkingTreeDiffError::GitUnavailable);
    }
    let mut paths = Vec::new();
    for raw in output.stdout.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        // Unix repositories can track literal backslashes in filenames. Such
        // paths cannot enter the portable index, but an unsupported file type
        // should not prevent unrelated source files from being indexed.
        if unportable_non_source_git_path(raw) {
            continue;
        }
        let path =
            git_relative_path(raw).map_err(|_| crate::git::WorkingTreeDiffError::IndexStale)?;
        if !has_skipped_component(&path) {
            // Retain missing and non-regular tracked entries. Admission and
            // freshness checks must see them and fail closed instead of
            // mistaking a filtered Git inventory for a complete one.
            paths.push(path);
        }
    }
    Ok(paths)
}

// Ignore .ignore files to match Git. The watcher also applies parent .gitignore
// rules, so it can miss a tracked file excluded above the worktree. The next
// managed MCP refresh reconciles these paths against Git.
pub(crate) fn source_walk_builder(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .ignore(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .filter_entry(|entry| !is_skipped_dir(entry.file_name().to_str().unwrap_or("")));
    builder
}

/// A count of listed paths and a sorted sample of the first
/// [`SKIPPED_PATH_SAMPLE_LIMIT`] of them. The paths themselves are not kept.
#[derive(Debug, Default)]
pub(crate) struct PathTally {
    pub(crate) count: u32,
    sample: BTreeSet<String>,
}

impl PathTally {
    fn add(&mut self, path: Option<String>) {
        self.count = self.count.saturating_add(1);
        if let Some(path) = path {
            self.sample.insert(path);
            if self.sample.len() > SKIPPED_PATH_SAMPLE_LIMIT {
                self.sample.pop_last();
            }
        }
    }

    pub(crate) fn sample(&self) -> Vec<String> {
        self.sample.iter().cloned().collect()
    }
}

/// The listed paths of one inventory: the source files to index, and only a
/// tally of everything else, so a large non-source tree costs no memory.
#[derive(Debug, Default)]
pub(crate) struct SourceInventory {
    pub(crate) sources: Vec<PathBuf>,
    pub(crate) other_files: PathTally,
    /// Git submodules (gitlinks). Their files belong to another repository and
    /// are never indexed.
    pub(crate) submodules: PathTally,
    /// Repository-relative directories the walk outside Git could not read.
    unreadable_directories: Vec<String>,
}

impl SourceInventory {
    /// An unreadable directory hides whether its indexed sources still
    /// exist, so the inventory is incomplete only when it holds some.
    /// Without indexed sources it is skipped like an ignored directory.
    pub(crate) fn ensure_covers<'a>(
        &self,
        mut indexed: impl Iterator<Item = &'a str>,
    ) -> Result<(), IndexError> {
        let hidden = indexed.find(|path| {
            self.unreadable_directories.iter().any(|directory| {
                path.strip_prefix(directory.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        });
        match hidden {
            Some(path) => Err(IndexError::Other(format!(
                "source walk failed: cannot read the directory that holds indexed source {path}"
            ))),
            None => Ok(()),
        }
    }

    pub(crate) fn scanned(&self) -> u32 {
        (self.sources.len() as u32)
            .saturating_add(self.other_files.count)
            .saturating_add(self.submodules.count)
    }
}

pub(crate) fn source_candidates_bounded(
    root: &RootCapability,
    limit: usize,
    control: ReadControl<'_>,
) -> Result<SourceInventory, IndexError> {
    control.check().map_err(index_error_from_read)?;
    root.verify().map_err(index_error_from_read)?;
    let output = crate::git::run_bounded_git_controlled(
        root.canonical_root(),
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ],
        None,
        GIT_TRACKED_PATH_OUTPUT_LIMIT,
        control.deadline,
        control.interrupted,
    );
    let output = match output {
        // Without a Git binary nothing can say which files Git would list,
        // so the walk with Git's ignore rules is the inventory.
        Err(crate::git::WorkingTreeDiffError::GitUnavailable) => {
            return walked_source_candidates(root, limit, control);
        }
        output => output.map_err(|error| git_inventory_error(error, control))?,
    };
    if !output.success {
        if !inside_git_work_tree(root, control)? {
            return walked_source_candidates(root, limit, control);
        }
        return Err(IndexError::Other("git source inventory unavailable".into()));
    }
    let submodule_paths = submodule_paths(root, control)?;
    // Only files an extractor reads count toward the cap and are kept.
    let mut sources = BTreeSet::new();
    let mut inventory = SourceInventory::default();
    for raw in output.stdout.split(|byte| *byte == 0) {
        control.check().map_err(index_error_from_read)?;
        if raw.is_empty() {
            continue;
        }
        if unportable_non_source_git_path(raw) {
            continue;
        }
        let relative = git_relative_path(raw)?;
        if has_skipped_component(&relative) {
            continue;
        }
        let display = relative.to_str().map(str::to_string);
        if submodule_paths.contains(&relative) {
            inventory.submodules.add(display);
        } else if extractor_for_path(&relative).is_some() {
            sources.insert(root.canonical_root().join(relative));
            if sources.len() > limit {
                return Err(IndexError::LimitExceeded {
                    dimension: "source_candidates",
                    cap: limit as u64,
                });
            }
        } else {
            inventory.other_files.add(display);
        }
    }
    root.verify().map_err(index_error_from_read)?;
    inventory.sources = sources.into_iter().collect();
    Ok(inventory)
}

/// Paths `.gitmodules` declares at the index root. Git lists each submodule
/// as one entry, which is skipped and counted as a submodule.
fn submodule_paths(
    root: &RootCapability,
    control: ReadControl<'_>,
) -> Result<HashSet<PathBuf>, IndexError> {
    if !root
        .canonical_root()
        .join(".gitmodules")
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Ok(HashSet::new());
    }
    let output = crate::git::run_bounded_git_controlled(
        root.canonical_root(),
        &[
            "config",
            "--file",
            ".gitmodules",
            "--no-includes",
            "-z",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ],
        None,
        GIT_TRACKED_PATH_OUTPUT_LIMIT,
        control.deadline,
        control.interrupted,
    )
    .map_err(|error| git_inventory_error(error, control))?;
    // A `.gitmodules` that Git cannot read declares nothing. Its gitlinks are
    // still skipped, only counted as unsupported paths instead.
    if !output.success {
        return Ok(HashSet::new());
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|record| {
            let value = record.splitn(2, |byte| *byte == b'\n').nth(1)?;
            git_relative_path(value).ok()
        })
        .collect())
}

fn git_inventory_error(
    error: crate::git::WorkingTreeDiffError,
    control: ReadControl<'_>,
) -> IndexError {
    match error {
        crate::git::WorkingTreeDiffError::GitTimeout
            if control.interrupted.is_some_and(|check| check()) =>
        {
            IndexError::Cancelled
        }
        crate::git::WorkingTreeDiffError::GitTimeout => IndexError::DeadlineExceeded,
        // The path list is capped in bytes, which also bounds manual indexing.
        crate::git::WorkingTreeDiffError::GitOutputLimit => IndexError::LimitExceeded {
            dimension: "source_inventory_bytes",
            cap: GIT_TRACKED_PATH_OUTPUT_LIMIT as u64,
        },
        error => IndexError::Other(error.to_string()),
    }
}

fn inside_git_work_tree(
    root: &RootCapability,
    control: ReadControl<'_>,
) -> Result<bool, IndexError> {
    match crate::git::run_bounded_git_controlled(
        root.canonical_root(),
        &["rev-parse", "--is-inside-work-tree"],
        None,
        64,
        control.deadline,
        control.interrupted,
    ) {
        Ok(output) => Ok(output.success && output.stdout.trim_ascii() == b"true"),
        Err(crate::git::WorkingTreeDiffError::GitUnavailable) => Ok(false),
        Err(error) => Err(git_inventory_error(error, control)),
    }
}

/// Inventory for a root outside any Git work tree, with Git's ignore rules.
fn walked_source_candidates(
    root: &RootCapability,
    limit: usize,
    control: ReadControl<'_>,
) -> Result<SourceInventory, IndexError> {
    let mut sources = BTreeSet::new();
    let mut inventory = SourceInventory::default();
    for entry in source_walk_builder(root.canonical_root()).build() {
        control.check().map_err(index_error_from_read)?;
        let entry = match entry {
            Ok(entry) => entry,
            // A path removed during the walk is absent from the inventory, as
            // it is from the next walk.
            Err(error)
                if error
                    .io_error()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                continue
            }
            Err(error) => match unreadable_walk_directory(root.canonical_root(), &error) {
                Some(directory) => {
                    inventory.unreadable_directories.push(directory);
                    continue;
                }
                None => return Err(IndexError::Other(format!("source walk failed: {error}"))),
            },
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if extractor_for_path(entry.path()).is_some() {
            sources.insert(entry.into_path());
            if sources.len() > limit {
                return Err(IndexError::LimitExceeded {
                    dimension: "source_candidates",
                    cap: limit as u64,
                });
            }
        } else {
            let display = repository_relative_path(root.canonical_root(), entry.path()).ok();
            inventory.other_files.add(display);
        }
    }
    root.verify().map_err(index_error_from_read)?;
    inventory.sources = sources.into_iter().collect();
    Ok(inventory)
}

/// The repository-relative directory a walk error names when that directory
/// exists but denies reading. Any other error leaves the inventory unknown.
fn unreadable_walk_directory(root: &Path, error: &ignore::Error) -> Option<String> {
    match error {
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            unreadable_walk_directory(root, err)
        }
        ignore::Error::WithPath { path, err } => {
            let denied = err
                .io_error()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied);
            let directory = path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir());
            (denied && directory)
                .then(|| repository_relative_path(root, path).ok())
                .flatten()
        }
        _ => None,
    }
}

/// The one source inventory for manual indexing, auto-refresh and freshness:
/// `git ls-files --cached --others --exclude-standard` inside a Git work
/// tree, otherwise a walk with the same ignore rules.
fn source_candidates(root: &Path, control: ReadControl<'_>) -> Result<SourceInventory, IndexError> {
    let root = RootCapability::open(root).map_err(index_error_from_read)?;
    source_candidates_bounded(&root, usize::MAX, control)
}

/// Sorted stale paths, plus a sample of listed sources that exist but are not
/// regular files, such as symlinks. Those never index, so they are stale only
/// while the index still holds rows for them.
#[derive(Debug, Default)]
pub(crate) struct StaleScan {
    pub(crate) paths: Vec<String>,
    pub(crate) unindexable: Vec<String>,
    /// Git submodules in the inventory. They are never indexed.
    pub(crate) submodules: u32,
}

/// A listed source that exists but is not a regular file, such as a symlink.
/// Read errors and concurrent replacements can clear on retry, so they are
/// not unindexable.
fn is_unindexable_source(root: &RootCapability, path: &Path, control: ReadControl<'_>) -> bool {
    matches!(
        inspect_path_kind_with_capability(root, path, control),
        Ok(BoundedPathKind::Other | BoundedPathKind::Directory)
    )
}

pub(crate) fn stale_paths_controlled(
    store: &crate::store::Store,
    root: &Path,
    cap: usize,
    source_cap: usize,
    source_bytes_cap: u64,
    control: crate::bounded_fs::ReadControl<'_>,
) -> Result<StaleScan, crate::indexer::IndexError> {
    if cap == 0 {
        return Ok(StaleScan::default());
    }
    control
        .check()
        .map_err(crate::indexer::index_error_from_read)?;
    let root_capability = crate::bounded_fs::RootCapability::open(root)
        .map_err(crate::indexer::index_error_from_read)?;
    let indexed_entries = store
        .file_mtimes_bounded(source_cap)
        .map_err(|error| crate::indexer::IndexError::Other(error.to_string()))?
        .ok_or(crate::indexer::IndexError::LimitExceeded {
            dimension: "source_candidates",
            cap: source_cap as u64,
        })?;
    let indexed: HashMap<String, i64> = indexed_entries.into_iter().collect();
    let inventory =
        crate::indexer::source_candidates_bounded(&root_capability, source_cap, control)?;
    inventory.ensure_covers(indexed.keys().map(String::as_str))?;
    let submodules = inventory.submodules.count;
    let mut declared_bytes = 0_u64;
    let mut seen = HashSet::new();
    let mut stale = Vec::new();
    let mut unindexable = Vec::new();
    let mut absent_candidates = Vec::new();
    for path in inventory.sources {
        control
            .check()
            .map_err(crate::indexer::index_error_from_read)?;
        let relative = path
            .strip_prefix(root_capability.canonical_root())
            .map_err(|_| crate::indexer::IndexError::SnapshotChanged)?;
        let relative = crate::bounded_fs::normalize_repository_relative_path(relative)
            .map_err(crate::indexer::index_error_from_read)?;
        let admitted = match crate::indexer::source_admission_with_capability(
            &root_capability,
            &path,
            control,
        ) {
            Ok(file) => file,
            Err(crate::indexer::IndexError::Skipped(_)) => continue,
            Err(crate::indexer::IndexError::Missing) => {
                let absence =
                    crate::bounded_fs::inspect_absent_path(&root_capability, &path, control)
                        .map_err(crate::indexer::index_error_from_read)?
                        .ok_or(crate::indexer::IndexError::SnapshotChanged)?;
                absent_candidates.push((path, absence));
                seen.insert(relative.clone());
                if indexed.contains_key(&relative) {
                    stale.push(relative);
                    if stale.len() >= cap {
                        break;
                    }
                }
                continue;
            }
            Err(crate::indexer::IndexError::Cancelled) => {
                return Err(crate::indexer::IndexError::Cancelled)
            }
            Err(crate::indexer::IndexError::DeadlineExceeded) => {
                return Err(crate::indexer::IndexError::DeadlineExceeded)
            }
            Err(crate::indexer::IndexError::LimitExceeded { dimension, cap }) => {
                return Err(crate::indexer::IndexError::LimitExceeded { dimension, cap })
            }
            Err(_) => {
                // A full index skips an unindexable path and purges its old
                // rows, so only those rows make it stale.
                let skipped = is_unindexable_source(&root_capability, &path, control);
                if skipped {
                    push_path_sample(&mut unindexable, &relative);
                }
                seen.insert(relative.clone());
                if skipped && !indexed.contains_key(&relative) {
                    continue;
                }
                stale.push(relative);
                if stale.len() >= cap {
                    break;
                }
                continue;
            }
        };
        declared_bytes = declared_bytes.checked_add(admitted.declared_len).ok_or(
            crate::indexer::IndexError::LimitExceeded {
                dimension: "source_declared_bytes",
                cap: source_bytes_cap,
            },
        )?;
        if declared_bytes > source_bytes_cap {
            return Err(crate::indexer::IndexError::LimitExceeded {
                dimension: "source_declared_bytes",
                cap: source_bytes_cap,
            });
        }
        // Parsing rejects NUL bytes anywhere in a source file. Admission only
        // sniffs the prefix, so verify the whole file for paths the index omitted.
        if !indexed.contains_key(&relative)
            && crate::indexer::source_is_binary_after_admission(
                &root_capability,
                &path,
                admitted.identity,
                control,
            )?
        {
            seen.insert(relative);
            continue;
        }
        seen.insert(relative.clone());
        if indexed
            .get(&relative)
            .is_none_or(|stored| admitted.modified_millis != *stored)
        {
            stale.push(relative);
            if stale.len() >= cap {
                break;
            }
        }
    }
    // The inventory is complete, so an indexed path outside it is one a full
    // index would purge, even when the file still exists, as an ignored one does.
    if stale.len() < cap {
        for indexed_path in indexed.keys() {
            control
                .check()
                .map_err(crate::indexer::index_error_from_read)?;
            if !seen.contains(indexed_path) {
                stale.push(indexed_path.clone());
                if stale.len() >= cap {
                    break;
                }
            }
        }
    }
    root_capability
        .verify()
        .map_err(crate::indexer::index_error_from_read)?;
    for (path, expected) in absent_candidates {
        let observed = crate::bounded_fs::inspect_absent_path(&root_capability, &path, control)
            .map_err(crate::indexer::index_error_from_read)?;
        if observed
            .as_ref()
            .is_none_or(|observed| !expected.matches(observed))
        {
            return Err(crate::indexer::IndexError::SnapshotChanged);
        }
    }
    stale.sort();
    unindexable.sort();
    Ok(StaleScan {
        paths: stale,
        unindexable,
        submodules,
    })
}

/// Stateful ignore matcher for watcher events. It applies the same gitignore
/// and global-ignore rules as the initial walk, including nested `.gitignore`s.
pub(crate) struct SourceMatcher {
    root: PathBuf,
    matcher: IncrementalIgnore,
    tracked: HashSet<PathBuf>,
}

impl SourceMatcher {
    pub(crate) fn new(root: &Path) -> Self {
        let matcher = source_walk_builder(root)
            .build_matchers()
            .into_iter()
            .next()
            .expect("one ignore matcher for one source root");
        let mut tracked = HashSet::new();
        for relative in git_tracked_relative_paths(root) {
            let absolute = root.join(&relative);
            tracked.insert(relative);
            tracked.insert(absolute.canonicalize().unwrap_or(absolute));
        }
        Self {
            root: root.to_path_buf(),
            matcher,
            tracked,
        }
    }

    pub(crate) fn is_ignored(&mut self, path: &Path, is_dir: bool) -> bool {
        let Some(relative) = path
            .strip_prefix(&self.root)
            .ok()
            .map(Path::to_path_buf)
            .or_else(|| self.matcher.normalize(path))
        else {
            return true;
        };
        if relative
            .components()
            .any(|component| is_skipped_dir(component.as_os_str().to_str().unwrap_or("")))
        {
            return true;
        }
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if self.tracked.contains(&relative) || self.tracked.contains(&canonical) {
            return false;
        }
        self.matcher.matched(relative, is_dir).is_ignore()
    }
}

/// First `# Heading` line of a markdown spec — falls back to the filename
/// (minus extension) if no heading exists.
fn extract_spec_title(body: &str, filename: &str) -> String {
    for line in crate::document_sections::prose_lines(crate::spec::markdown_body(body)) {
        let trimmed = line.text.trim();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let t = rest.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    filename.trim_end_matches(".md").to_string()
}

pub(crate) fn guess_language_for(rel_path: &str) -> Option<&'static str> {
    let extension = Path::new(rel_path)
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();
    if matches!(extension.as_str(), "py" | "pyi") {
        Some("python")
    } else if extension == "vue" {
        Some("vue")
    } else if extension == "tsx" {
        Some("tsx")
    } else if matches!(extension.as_str(), "ts" | "mts" | "cts") {
        Some("typescript")
    } else if matches!(extension.as_str(), "jsx" | "js" | "mjs" | "cjs") {
        // `.jsx` is a JavaScript dialect — store as "javascript", not a distinct
        // "jsx". The MCP `language` enum and `lang_from_ext` already treat it as
        // javascript; "jsx" made `.jsx` symbols invisible to every
        // `language: "javascript"` filter.
        Some("javascript")
    } else if extension == "rs" {
        Some("rust")
    } else if extension == "cs" {
        Some("csharp")
    } else if extension == "go" {
        Some("go")
    } else if extension == "java" {
        Some("java")
    } else if matches!(extension.as_str(), "php" | "phtml") {
        Some("php")
    } else if matches!(
        extension.as_str(),
        "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "tpp"
    ) {
        Some("cpp")
    } else {
        None
    }
}

pub(crate) fn parse_one(
    path: &Path,
    root: &Path,
    extractor: &dyn LanguageExtractor,
) -> Result<PendingFile, IndexError> {
    let source = read_source_bounded(path, root, ReadControl::default())?;
    let rel = repository_relative_path(root, path)?;
    parse_blob(&rel, &source.bytes, source.modified_millis, extractor)
}

fn parse_one_with_concepts(
    path: &Path,
    root: &Path,
    extractor: &dyn LanguageExtractor,
) -> Result<IndexedPendingFile, IndexError> {
    let source = read_source_bounded(path, root, ReadControl::default())?;
    let rel = repository_relative_path(root, path)?;
    parse_blob_with_concepts(&rel, &source.bytes, source.modified_millis, extractor)
}

#[cfg(test)]
fn parse_one_controlled(
    path: &Path,
    root: &Path,
    root_capability: &RootCapability,
    expected_identity: StableFileIdentity,
    extractor: &dyn LanguageExtractor,
    control: ReadControl<'_>,
) -> Result<PendingFile, IndexError> {
    let source = read_regular_file_expected(
        root_capability,
        path,
        MAX_INDEXABLE_FILE_SIZE,
        MAX_INDEXABLE_FILE_SIZE,
        control,
        Some(expected_identity),
    )
    .map_err(index_error_from_read)?;
    if is_binary_content(&source.bytes[..source.bytes.len().min(BINARY_SNIFF_BYTES as usize)]) {
        return Err(IndexError::Skipped(IndexSkipReason::Binary));
    }

    let rel = repository_relative_path(root, path)?;

    parse_blob(&rel, &source.bytes, source.modified_millis, extractor)
}

fn parse_one_with_concepts_controlled(
    path: &Path,
    root: &Path,
    root_capability: &RootCapability,
    expected_identity: StableFileIdentity,
    extractor: &dyn LanguageExtractor,
    control: ReadControl<'_>,
) -> Result<IndexedPendingFile, IndexError> {
    let source = read_regular_file_expected(
        root_capability,
        path,
        MAX_INDEXABLE_FILE_SIZE,
        MAX_INDEXABLE_FILE_SIZE,
        control,
        Some(expected_identity),
    )
    .map_err(index_error_from_read)?;
    if is_binary_content(&source.bytes[..source.bytes.len().min(BINARY_SNIFF_BYTES as usize)]) {
        return Err(IndexError::Skipped(IndexSkipReason::Binary));
    }
    let rel = repository_relative_path(root, path)?;
    parse_blob_with_concepts(&rel, &source.bytes, source.modified_millis, extractor)
}

pub(crate) fn source_admission_controlled(
    root: &Path,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<crate::bounded_fs::BoundedFile, IndexError> {
    let root = RootCapability::open(root).map_err(index_error_from_read)?;
    source_admission_with_capability(&root, path, control)
}

pub(crate) fn source_admission_with_capability(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<crate::bounded_fs::BoundedFile, IndexError> {
    let prefix = read_regular_file_with_capability(
        root,
        path,
        MAX_INDEXABLE_FILE_SIZE,
        BINARY_SNIFF_BYTES,
        control,
    )
    .map_err(index_error_from_read)?;
    if is_binary_content(&prefix.bytes) {
        return Err(IndexError::Skipped(IndexSkipReason::Binary));
    }
    Ok(prefix)
}

pub(crate) fn source_is_binary_after_admission(
    root: &RootCapability,
    path: &Path,
    expected_identity: StableFileIdentity,
    control: ReadControl<'_>,
) -> Result<bool, IndexError> {
    let source = read_regular_file_expected(
        root,
        path,
        MAX_INDEXABLE_FILE_SIZE,
        MAX_INDEXABLE_FILE_SIZE,
        control,
        Some(expected_identity),
    )
    .map_err(index_error_from_read)?;
    Ok(is_binary_content(&source.bytes))
}

fn read_source_bounded(
    path: &Path,
    root: &Path,
    control: ReadControl<'_>,
) -> Result<crate::bounded_fs::BoundedFile, IndexError> {
    let source = read_regular_file(
        root,
        path,
        MAX_INDEXABLE_FILE_SIZE,
        MAX_INDEXABLE_FILE_SIZE,
        control,
    )
    .map_err(index_error_from_read)?;
    if is_binary_content(&source.bytes[..source.bytes.len().min(BINARY_SNIFF_BYTES as usize)]) {
        return Err(IndexError::Skipped(IndexSkipReason::Binary));
    }
    Ok(source)
}

pub(crate) fn index_error_from_read(error: BoundedReadError) -> IndexError {
    match error {
        BoundedReadError::TooLarge { size, .. } => {
            IndexError::Skipped(IndexSkipReason::TooLarge { size })
        }
        BoundedReadError::Interrupted => IndexError::Cancelled,
        BoundedReadError::DeadlineExceeded => IndexError::DeadlineExceeded,
        BoundedReadError::SnapshotChanged
        | BoundedReadError::OutsideRoot
        | BoundedReadError::InvalidPath
        | BoundedReadError::NotRegular => IndexError::SnapshotChanged,
        BoundedReadError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
            IndexError::Missing
        }
        BoundedReadError::Io(error) => IndexError::Io(error.to_string()),
    }
}

pub(crate) fn is_binary_content(content: &[u8]) -> bool {
    !matches!(content, [0xff, 0xfe, ..] | [0xfe, 0xff, ..]) && content.contains(&0)
}

fn source_for_parser(source: &[u8]) -> Result<Cow<'_, [u8]>, IndexError> {
    let (little_endian, body) = match source {
        [0xff, 0xfe, rest @ ..] => (true, rest),
        [0xfe, 0xff, rest @ ..] => (false, rest),
        _ if is_binary_content(source) => {
            return Err(IndexError::Skipped(IndexSkipReason::Binary));
        }
        _ => return Ok(Cow::Borrowed(source)),
    };
    if body.len() % 2 != 0 {
        return Err(IndexError::Parse("odd-length UTF-16 source".to_string()));
    }
    let (pairs, remainder) = body.as_chunks::<2>();
    debug_assert!(remainder.is_empty());
    let units = pairs
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect::<Vec<_>>();
    let decoded = String::from_utf16(&units)
        .map_err(|_| IndexError::Parse("invalid UTF-16 source".to_string()))?;
    Ok(Cow::Owned(decoded.into_bytes()))
}

/// Parse a file's bytes WITHOUT touching the filesystem. Used by
/// `mmcg_symbols_changed_since`, which needs the symbol set at an old git ref —
/// bytes come from `git show <ref>:<path>`, not disk.
///
/// `mtime` is caller-supplied; for git-blob parsing pass `0` (result is
/// transient, never stored). `rel_path` is relative to the project root and
/// picks the extractor via its extension.
pub(crate) fn parse_blob(
    rel_path: &str,
    source: &[u8],
    mtime: i64,
    extractor: &dyn LanguageExtractor,
) -> Result<PendingFile, IndexError> {
    parse_blob_internal(rel_path, source, mtime, extractor, false, false)
        .map(|parsed| parsed.pending)
}

/// Baseline uniqueness needs a complete syntax tree. Keep normal indexing's
/// recovery behavior, but reject recovered trees for removal authorization.
pub(crate) fn parse_baseline_blob(
    rel_path: &str,
    source: &[u8],
    extractor: &dyn LanguageExtractor,
) -> Result<PendingFile, IndexError> {
    parse_blob_internal(rel_path, source, 0, extractor, false, true).map(|parsed| parsed.pending)
}

fn parse_blob_with_concepts(
    rel_path: &str,
    source: &[u8],
    mtime: i64,
    extractor: &dyn LanguageExtractor,
) -> Result<IndexedPendingFile, IndexError> {
    parse_blob_internal(rel_path, source, mtime, extractor, true, false)
}

fn parse_blob_internal(
    rel_path: &str,
    source: &[u8],
    mtime: i64,
    extractor: &dyn LanguageExtractor,
    collect_documentation: bool,
    reject_syntax_errors: bool,
) -> Result<IndexedPendingFile, IndexError> {
    let parser_source = source_for_parser(source)?;
    let mut parser = Parser::new();
    let language = extractor.language();
    parser
        .set_language(&language)
        .map_err(|e| IndexError::Parse(e.to_string()))?;
    let tree = parser
        .parse(parser_source.as_ref(), None)
        .ok_or_else(|| IndexError::Parse("tree-sitter parse returned None".to_string()))?;
    if reject_syntax_errors && tree.root_node().has_error() {
        return Err(IndexError::Parse("baseline contains syntax errors".into()));
    }
    if reject_syntax_errors && extractor.name() == "vue" {
        vue::validate_baseline_scripts(&tree, parser_source.as_ref())?;
    }

    let line_count = parser_source.iter().filter(|&&b| b == b'\n').count() as u32 + 1;
    let language = guess_language_for(rel_path).unwrap_or("").to_string();
    let mut pending = PendingFile {
        path: rel_path.to_string(),
        mtime,
        content_sha256: crate::hex::sha256(source),
        language,
        symbols: Vec::new(),
        edges: Vec::new(),
    };

    // Synthetic module symbol — owns top-level imports and module-scope calls.
    pending.symbols.push(PendingSymbol {
        name: "<module>".to_string(),
        kind: "module".to_string(),
        line_start: 1,
        line_end: line_count,
        signature: Some(format!("module {rel_path}")),
        parent_index: None,
        decorators: None,
    });
    let module_index = pending.symbols.len() - 1;

    extractor.extract(&tree, parser_source.as_ref(), &mut pending, module_index);
    let candidates = if collect_documentation {
        match pending.language.as_str() {
            "rust" => rust_lang::collect_concept_documentation(
                &tree,
                parser_source.as_ref(),
                &pending,
                module_index,
            ),
            "python" => python::collect_concept_documentation(
                &tree,
                parser_source.as_ref(),
                &pending,
                module_index,
            ),
            "typescript" | "tsx" => {
                typescript::collect_concept_documentation(&tree, parser_source.as_ref(), &pending)
            }
            "javascript" => {
                javascript::collect_concept_documentation(&tree, parser_source.as_ref(), &pending)
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let documentation = build_concept_documentation_corpus(&pending.language, candidates);
    Ok(IndexedPendingFile {
        pending,
        documentation,
    })
}

#[derive(Debug)]
pub enum IndexError {
    Io(String),
    Parse(String),
    Other(String),
    Skipped(IndexSkipReason),
    Missing,
    SnapshotChanged,
    Cancelled,
    DeadlineExceeded,
    LimitExceeded {
        dimension: &'static str,
        cap: u64,
    },
    /// Another writer holds the index. Retrying later succeeds.
    Busy,
}

/// A writer that finds the index locked gets a retryable [`IndexError::Busy`],
/// whether it waited for the writer lock or for SQLite itself.
pub(crate) fn store_error(error: rusqlite::Error) -> IndexError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            IndexError::Busy
        }
        _ => IndexError::Other(error.to_string()),
    }
}

fn ensure_indexing_active(store: &Store) -> Result<(), IndexError> {
    if store.work_interrupted() {
        Err(match store.interrupt_source() {
            Some(crate::store::InterruptSource::Cancel) => IndexError::Cancelled,
            Some(crate::store::InterruptSource::Budget) => IndexError::DeadlineExceeded,
            None => IndexError::Other("indexing interrupted".to_string()),
        })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexSkipReason {
    Binary,
    TooLarge { size: u64 },
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IndexError::Io(m) => write!(f, "io: {m}"),
            IndexError::Parse(m) => write!(f, "parse: {m}"),
            IndexError::Other(m) => write!(f, "other: {m}"),
            IndexError::Missing => write!(f, "source path is absent"),
            IndexError::SnapshotChanged => write!(f, "snapshot changed during bounded read"),
            IndexError::Cancelled => write!(f, "indexing cancelled"),
            IndexError::DeadlineExceeded => write!(f, "indexing deadline exceeded"),
            IndexError::LimitExceeded { dimension, cap } => {
                write!(f, "refresh limit exceeded: {dimension} > {cap}")
            }
            IndexError::Busy => write!(
                f,
                "the index is busy: another process is writing it; retry when it finishes"
            ),
            IndexError::Skipped(IndexSkipReason::Binary) => write!(f, "skipped binary source"),
            IndexError::Skipped(IndexSkipReason::TooLarge { size }) => write!(
                f,
                "skipped source with {size} bytes (limit {MAX_INDEXABLE_FILE_SIZE})"
            ),
        }
    }
}

impl std::error::Error for IndexError {}

#[cfg(test)]
fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(test)]
mod incremental_tests {
    use super::*;
    use crate::store::Store;
    use std::env;
    use std::fs;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    fn setup(name: &str) -> (PathBuf, PathBuf) {
        let dir = env::temp_dir().join(format!("mmcg-incr-{}-{name}", std::process::id()));
        if dir.exists() {
            fs::remove_dir_all(&dir).ok();
        }
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("idx.db");
        (dir, db)
    }

    fn commit_all(dir: &Path) {
        git(dir, &["add", "-A"]);
        git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "change",
            ],
        );
    }

    fn head(dir: &Path) -> String {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn a_complete_index_records_head_and_the_sources_that_differ_from_it() {
        let (dir, db) = setup("indexed_commit");
        fs::write(dir.join("clean.rs"), "pub fn clean() {}\n").unwrap();
        fs::write(dir.join("dirty.rs"), "pub fn dirty() {}\n").unwrap();
        git(&dir, &["init", "-q"]);
        commit_all(&dir);
        fs::write(dir.join("dirty.rs"), "pub fn edited() {}\n").unwrap();
        fs::write(dir.join("new.rs"), "pub fn new() {}\n").unwrap();
        fs::write(dir.join("notes.txt"), "not a source\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, false).unwrap();

        let bound = store.indexed_commit().unwrap().expect("a recorded commit");
        assert_eq!(bound.commit, head(&dir));
        assert_eq!(
            bound.changed_paths.into_iter().collect::<Vec<_>>(),
            vec!["dirty.rs", "new.rs"]
        );

        fs::write(dir.join("clean.rs"), "pub fn clean_edit() {}\n").unwrap();
        Indexer::new(&dir)
            .index_one(&mut store, &dir.join("clean.rs"))
            .unwrap();
        store.purge_file("gone.rs").unwrap();
        let bound = store.indexed_commit().unwrap().expect("still recorded");
        assert_eq!(
            bound.changed_paths.into_iter().collect::<Vec<_>>(),
            vec!["clean.rs", "dirty.rs", "gone.rs", "new.rs"],
            "a write outside a complete index lists its path"
        );

        commit_all(&dir);
        Indexer::new(&dir).index_all(&mut store, false).unwrap();
        let bound = store.indexed_commit().unwrap().expect("a recorded commit");
        assert_eq!(bound.commit, head(&dir));
        assert!(bound.changed_paths.is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_index_from_the_v11_extractor_contract_is_rebuilt() {
        let (dir, db) = setup("v11_contract");
        fs::write(
            dir.join("tone.cpp"),
            "enum class Tone : int;\nenum class Tone : int { Warm };\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        store
            .set_meta(EXTRACTOR_CONTRACT_META_KEY, "mmcg-extractors-v11")
            .unwrap();
        assert!(!store.extractor_contract_current().unwrap());
        let stats = indexer.index_all(&mut store, false).unwrap();
        assert!(stats.extractor_contract_rebuilt);
        assert_eq!(stats.files_indexed, 1);
        assert!(store.extractor_contract_current().unwrap());
        fs::remove_dir_all(&dir).ok();
    }

    fn enum_rows(store: &Store) -> Vec<(String, String, bool)> {
        store
            .cpp_enum_rows()
            .unwrap()
            .into_iter()
            .map(|row| {
                let opaque = crate::opaque_enums::is_opaque("enum", row.signature.as_deref());
                (row.file_path, row.key, opaque)
            })
            .collect()
    }

    fn row(file: &str, key: &str, opaque: bool) -> (String, String, bool) {
        (file.to_string(), key.to_string(), opaque)
    }

    #[test]
    fn a_failed_record_of_left_out_enums_rolls_back_the_file_write() {
        let (dir, db) = setup("opaque_enum_record_atomic");
        fs::write(
            dir.join("tone.cpp"),
            "enum class Tone : int { Warm, Cool };\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();

        // The meta write of the left-out keys fails.
        let other = rusqlite::Connection::open(&db).unwrap();
        other
            .execute_batch(&format!(
                "CREATE TRIGGER refuse_shadowed_insert BEFORE INSERT ON meta
                 WHEN NEW.key = '{key}' BEGIN SELECT RAISE(ABORT, 'refused'); END;
                 CREATE TRIGGER refuse_shadowed_update BEFORE UPDATE ON meta
                 WHEN NEW.key = '{key}' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                key = crate::opaque_enums::SHADOWED_META_KEY
            ))
            .unwrap();

        fs::write(dir.join("tone.hpp"), "enum class Tone : int;\n").unwrap();
        assert!(indexer
            .index_one(&mut store, &dir.join("tone.hpp"))
            .is_err());
        let rows: i64 = other
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path = 'tone.hpp'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0, "the header is not committed without its record");
        assert_eq!(enum_rows(&store), vec![row("tone.cpp", "Tone", false)]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_opaque_enum_defined_in_another_file_is_one_row() {
        let (dir, db) = setup("opaque_enum_across_files");
        fs::write(
            dir.join("tone.hpp"),
            "enum class Tone : int;\nnamespace paint { enum class Hue : int; }\nenum class Hue : int;\n",
        )
        .unwrap();
        let definition = "#include \"tone.hpp\"\nenum class Tone : int { Warm, Cool };\n\
                          namespace paint { enum class Hue : int { Red }; }\n";
        fs::write(dir.join("tone.cpp"), definition).unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        let merged = vec![
            row("tone.cpp", "Tone", false),
            row("tone.cpp", "paint::Hue", false),
            row("tone.hpp", "Hue", true),
        ];
        assert_eq!(enum_rows(&store), merged, "a full index");
        let explained = crate::queries::explain(&store, "Tone", None).unwrap();
        assert!(
            matches!(
                explained.match_status,
                crate::queries::ExplainMatchStatus::Matched
            ),
            "explain Tone finds one definition"
        );

        // Only the definition file changes, and the definition goes.
        fs::write(
            dir.join("tone.cpp"),
            "#include \"tone.hpp\"\nint unrelated;\n",
        )
        .unwrap();
        let stats = indexer.index_all(&mut store, false).unwrap();
        assert!(stats.complete());
        assert_eq!(
            enum_rows(&store),
            vec![
                row("tone.hpp", "Tone", true),
                row("tone.hpp", "paint::Hue", true),
                row("tone.hpp", "Hue", true),
            ],
            "the opaque rows come back"
        );

        // The definition comes back in one watcher write.
        fs::write(dir.join("tone.cpp"), definition).unwrap();
        indexer
            .index_one(&mut store, &dir.join("tone.cpp"))
            .unwrap();
        assert_eq!(enum_rows(&store), merged, "a single-file write");

        // Only the header changes.
        fs::write(
            dir.join("tone.hpp"),
            "// palette\nenum class Tone : int;\nnamespace paint { enum class Hue : int; }\nenum class Hue : int;\n",
        )
        .unwrap();
        indexer
            .index_one(&mut store, &dir.join("tone.hpp"))
            .unwrap();
        assert_eq!(enum_rows(&store), merged, "a header write");
        indexer.index_all(&mut store, true).unwrap();
        assert_eq!(enum_rows(&store), merged, "a forced full index");

        // The definition file goes.
        fs::remove_file(dir.join("tone.cpp")).unwrap();
        indexer.index_all(&mut store, false).unwrap();
        assert_eq!(
            enum_rows(&store),
            vec![
                row("tone.hpp", "Tone", true),
                row("tone.hpp", "paint::Hue", true),
                row("tone.hpp", "Hue", true),
            ],
            "a purged definition"
        );
        assert_eq!(
            store
                .meta_value(crate::opaque_enums::SHADOWED_META_KEY)
                .unwrap()
                .as_deref(),
            Some("{}")
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// A committed repository with `clean.rs` and `locked.rs`.
    fn committed_repository(name: &str) -> (PathBuf, PathBuf) {
        let (dir, db) = setup(name);
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("clean.rs"), "pub fn clean() {}\n").unwrap();
        fs::write(repo.join("locked.rs"), "pub fn locked() {}\n").unwrap();
        git(&repo, &["init", "-q"]);
        commit_all(&repo);
        (repo, db)
    }

    /// Makes `locked.rs` unreadable so the next full index is incomplete.
    /// Returns false where permissions do not stop reads, as for root.
    #[cfg(unix)]
    fn lock_a_source(repo: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let locked = repo.join("locked.rs");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        fs::read(&locked).is_err()
    }

    fn unlock_and_remove(repo: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(repo.join("locked.rs"), fs::Permissions::from_mode(0o644)).ok();
        }
        fs::remove_dir_all(repo.parent().unwrap()).ok();
    }

    #[cfg(unix)]
    #[test]
    fn an_incomplete_index_clears_the_commit_an_earlier_index_recorded() {
        let (repo, db) = committed_repository("incomplete_clears");
        let mut store = Store::open(&db).unwrap();
        assert!(Indexer::new(&repo)
            .index_all(&mut store, false)
            .unwrap()
            .complete());
        assert!(store.indexed_commit().unwrap().is_some());
        if lock_a_source(&repo) {
            fs::write(repo.join("clean.rs"), "pub fn edited() {}\n").unwrap();
            let stats = Indexer::new(&repo).index_all(&mut store, false).unwrap();
            assert!(!stats.complete(), "{stats:?}");
            for key in [
                "indexed_commit",
                "indexed_changed_paths",
                "indexed_rows_fingerprint",
            ] {
                assert_eq!(store.meta_value(key).unwrap(), None, "{key}");
            }
        }
        unlock_and_remove(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn an_incomplete_index_records_no_commit() {
        let (repo, db) = committed_repository("incomplete_records_none");
        let mut store = Store::open(&db).unwrap();
        if lock_a_source(&repo) {
            let stats = Indexer::new(&repo).index_all(&mut store, false).unwrap();
            assert!(!stats.complete(), "{stats:?}");
            assert_eq!(store.meta_value("indexed_commit").unwrap(), None);
        }
        unlock_and_remove(&repo);
    }

    #[test]
    fn a_commit_made_during_an_index_is_not_recorded() {
        let (repo, db) = committed_repository("commit_during_index");
        let mut store = Store::open(&db).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_repo = repo.clone();
        let indexer = Indexer::new(&repo).with_after_file_commit(move || {
            if !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
                git(
                    &hook_repo,
                    &[
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@example.com",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-q",
                        "--allow-empty",
                        "-m",
                        "during the index",
                    ],
                );
            }
        });
        assert!(indexer.index_all(&mut store, false).unwrap().complete());
        assert_eq!(store.meta_value("indexed_commit").unwrap(), None);
        assert_eq!(store.indexed_commit().unwrap(), None);
        unlock_and_remove(&repo);
    }

    #[test]
    fn a_source_edited_during_an_index_is_listed() {
        let (repo, db) = committed_repository("edit_during_index");
        let mut store = Store::open(&db).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_repo = repo.clone();
        let indexer = Indexer::new(&repo).with_after_file_commit(move || {
            if !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
                fs::write(
                    hook_repo.join("clean.rs"),
                    "pub fn edited_during_the_index() {}\n",
                )
                .unwrap();
            }
        });
        assert!(indexer.index_all(&mut store, false).unwrap().complete());
        let bound = store.indexed_commit().unwrap().expect("a recorded commit");
        assert_eq!(bound.commit, head(&repo));
        assert!(
            bound.changed_paths.contains("clean.rs"),
            "{:?}",
            bound.changed_paths
        );
        unlock_and_remove(&repo);
    }

    #[test]
    fn an_index_outside_a_git_worktree_records_no_commit() {
        let (dir, db) = setup("no_indexed_commit");
        fs::write(dir.join("lib.rs"), "pub fn lib() {}\n").unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, false).unwrap();
        assert_eq!(store.indexed_commit().unwrap(), None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn listing_past_the_limit_drops_the_recorded_commit() {
        let (dir, db) = setup("indexed_commit_limit");
        let store = Store::open(&db).unwrap();
        let listed: BTreeSet<String> = (0..crate::store::INDEXED_CHANGED_PATH_LIMIT)
            .map(|index| format!("src/file_{index}.rs"))
            .collect();
        store
            .set_indexed_commit(&IndexedCommit {
                commit: "a".repeat(40),
                changed_paths: listed,
            })
            .unwrap();
        store.upsert_file("src/file_0.rs", 1, 1).unwrap();
        assert!(store.indexed_commit().unwrap().is_some(), "already listed");
        store.upsert_file("src/one_more.rs", 1, 1).unwrap();
        assert_eq!(store.indexed_commit().unwrap(), None);
        assert_eq!(store.meta_value("indexed_commit").unwrap(), None);
        fs::remove_dir_all(&dir).ok();
    }

    fn documentation_matches(store: &Store, term: &str) -> Vec<String> {
        store
            .search_concepts(&format!("\"{term}\""), 50)
            .unwrap()
            .into_iter()
            .filter(|hit| hit.documentation_matched)
            .map(|hit| hit.name)
            .collect()
    }

    #[test]
    fn rust_concept_documentation_attaches_outer_and_module_docs_only() {
        let (dir, db) = setup("rust_concept_documentation");
        fs::write(
            dir.join("owned.rs"),
            "//! crate atlasquartz routing\n\
             // license ordinaryquartz\n\
             /// retryquartz handler\r\n\
             #[inline]\r\n\
             fn accepted() {}\r\n\
             /** ledgerquartz model */\n\
             struct Ledger;\n\
             /// outermodulequartz docs\n\
             mod nested {\n\
                 //! innermodulequartz docs\n\
             }\n\
             /// blankgapquartz ignored\n\
             \n\
             fn blank_gap() {}\n\
             // linecommentquartz ignored\n\
             fn ordinary() {}\n\
             fn trailing() {} /// trailingquartz ignored\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, true).unwrap();

        assert_eq!(documentation_matches(&store, "atlasquartz"), ["<module>"]);
        assert_eq!(documentation_matches(&store, "retryquartz"), ["accepted"]);
        assert_eq!(documentation_matches(&store, "ledgerquartz"), ["Ledger"]);
        assert_eq!(
            documentation_matches(&store, "outermodulequartz"),
            ["nested"]
        );
        assert_eq!(
            documentation_matches(&store, "innermodulequartz"),
            ["nested"]
        );
        for rejected in [
            "ordinaryquartz",
            "blankgapquartz",
            "linecommentquartz",
            "trailingquartz",
        ] {
            assert!(
                documentation_matches(&store, rejected).is_empty(),
                "unexpected Rust documentation match for {rejected}"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn python_concept_documentation_attaches_only_owned_plain_docstrings() {
        let (dir, db) = setup("python_concept_documentation");
        fs::write(
            dir.join("owned.py"),
            r#"# comment before module docs
"""modulequartz compass"""

def marker(fn):
    return fn

@marker
async def accepted():
    """asyncquartz orbit"""
    return 1

class Owned:
    """classquartz prism"""
    def method(self):
        """methodquartz amber"""
        return 1

def fstring():
    f"""fstringquartz {1}"""

def later():
    value = 1
    """laterquartz"""

def assigned():
    value = """assignedquartz"""

def concatenated(value):
    "concatquartz" + value
"#,
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, true).unwrap();

        assert_eq!(documentation_matches(&store, "modulequartz"), ["<module>"]);
        assert_eq!(documentation_matches(&store, "asyncquartz"), ["accepted"]);
        assert_eq!(documentation_matches(&store, "classquartz"), ["Owned"]);
        assert_eq!(documentation_matches(&store, "methodquartz"), ["method"]);
        for rejected in [
            "fstringquartz",
            "laterquartz",
            "assignedquartz",
            "concatquartz",
        ] {
            assert!(
                documentation_matches(&store, rejected).is_empty(),
                "unexpected Python documentation match for {rejected}"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ts_concept_documentation_attaches_jsdoc_to_namespaces_and_signatures() {
        let (dir, db) = setup("ts_signature_documentation");
        fs::write(
            dir.join("api.d.ts"),
            "/** namespacequartz billing api */\n\
             export namespace Billing {\n\
             \x20 /** innerquartz tax rules */\n\
             \x20 namespace Tax {}\n\
             }\n\
             export interface Repository {\n\
             \x20 /** signaturequartz lookup */\n\
             \x20 find(id: string): string;\n\
             }\n\
             export abstract class Store {\n\
             \x20 /** abstractquartz persist */\n\
             \x20 abstract save(): void;\n\
             }\n\
             /** declarequartz emitter */\n\
             export declare function emit(event: string): void;\n\
             /** ambientquartz logger */\n\
             declare function log(line: string): void;\n\
             /** enumquartz states */\n\
             export enum State { Draft }\n\
             /** aliasquartz id */\n\
             export type Id = string;\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, true).unwrap();

        for (term, owner) in [
            ("namespacequartz", "Billing"),
            ("innerquartz", "Tax"),
            ("signaturequartz", "find"),
            ("abstractquartz", "save"),
            ("declarequartz", "emit"),
            ("ambientquartz", "log"),
            ("enumquartz", "State"),
            ("aliasquartz", "Id"),
        ] {
            assert_eq!(documentation_matches(&store, term), [owner], "{term}");
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn js_ts_concept_documentation_attaches_immediate_jsdoc_through_export() {
        let (dir, db) = setup("js_ts_concept_documentation");
        fs::write(
            dir.join("owned.ts"),
            "/** @file headerquartz */\n\
             function headerTarget() {}\n\
             /** Copyright licensequartz */\n\
             function licenseTarget() {}\n\
             /** exportquartz handler */\n\
             export function accepted() {}\n\
             /** classquartz service */\n\
             export class Service {\n\
                 /** methodquartz action */\n\
                 run() {}\n\
             }\n\
             /** variablequartz callback */\n\
             export const Handler = () => 1;\n\
             /** blankgapquartz ignored */\n\
             \n\
             function blankGap() {}\n\
             /* ordinaryquartz ignored */\n\
             function ordinary() {}\n\
             function trailing() {} /** trailingquartz ignored */\n\
             /** stalequartz ignored */\n\
             const value = 1;\n\
             function afterValue() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join("owned.js"),
            "/** javascriptquartz export */\r\nexport function jsAccepted() {}\r\n\
             /** blankgapquartz ignored */\r\n  \r\nexport function detached() {}\r\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, true).unwrap();

        assert_eq!(documentation_matches(&store, "exportquartz"), ["accepted"]);
        assert_eq!(documentation_matches(&store, "classquartz"), ["Service"]);
        assert_eq!(documentation_matches(&store, "methodquartz"), ["run"]);
        assert_eq!(documentation_matches(&store, "variablequartz"), ["Handler"]);
        assert_eq!(
            documentation_matches(&store, "javascriptquartz"),
            ["jsAccepted"]
        );
        for rejected in [
            "blankgapquartz",
            "ordinaryquartz",
            "trailingquartz",
            "stalequartz",
            "headerquartz",
            "licensequartz",
        ] {
            assert!(
                documentation_matches(&store, rejected).is_empty(),
                "unexpected JS/TS documentation match for {rejected}"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concept_documentation_secret_patterns_omit_whole_candidates() {
        let (dir, db) = setup("concept_documentation_secrets");
        fs::write(
            dir.join("secrets.py"),
            r#"def private_material():
    """privatecanary -----BEGIN PRIVATE KEY----- material"""

def aws_material():
    """awscanary AKIAIOSFODNN7EXAMPLE"""

def bearer_material():
    """bearercanary Authorization: Bearer livecredential123"""

def json_bearer_material():
    """jsonbearercanary {"Authorization": "Bearer jsoncredential789"}"""

def password_material():
    """passwordcanary password = livecredential456"""

def api_key_material():
    """apiassignmentcanary stripe_api_key = liveexamplecredential"""

def unicode_space_material():
    """nbspcanary description{NBSP}stripe_api_key = liveunicodecredential"""

def prose():
    """rotationquartz explains token buckets and password rotation"""

def bearer_prose():
    """bearerwordquartz Authorization: Bearerish explanation"""

def placeholder():
    """placeholderquartz token = placeholder"""
"#
            .replace("{NBSP}", "\u{00a0}"),
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, true).unwrap();

        for omitted in [
            "privatecanary",
            "awscanary",
            "bearercanary",
            "jsonbearercanary",
            "passwordcanary",
            "apiassignmentcanary",
            "nbspcanary",
            "livecredential123",
            "livecredential456",
            "liveexamplecredential",
            "liveunicodecredential",
            "jsoncredential789",
        ] {
            assert!(
                documentation_matches(&store, omitted).is_empty(),
                "secret-like candidate leaked {omitted}"
            );
        }
        assert_eq!(documentation_matches(&store, "rotationquartz"), ["prose"]);
        assert_eq!(
            documentation_matches(&store, "bearerwordquartz"),
            ["bearer_prose"]
        );
        assert_eq!(
            documentation_matches(&store, "placeholderquartz"),
            ["placeholder"]
        );
        let stats = store.concept_documentation_stats().unwrap();
        assert_eq!(stats.indexed_documents, 3);
        assert_eq!(stats.secret_omitted, 7);
        assert_eq!(
            store
                .meta_value(crate::store::CONCEPT_DOCUMENTATION_SECRET_OMITTED_META_KEY)
                .unwrap()
                .as_deref(),
            Some("7")
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn concept_documentation_utf8_and_file_caps_are_stable() {
        let (utf8_dir, utf8_db) = setup("concept_documentation_utf8");
        let long_doc = format!(
            "def bounded():\n    \"\"\"utf8quartz {}\"\"\"\n",
            "界".repeat(900)
        );
        fs::write(utf8_dir.join("bounded.py"), long_doc).unwrap();
        let mut utf8_store = Store::open(&utf8_db).unwrap();
        Indexer::new(&utf8_dir)
            .index_all(&mut utf8_store, true)
            .unwrap();
        assert_eq!(
            documentation_matches(&utf8_store, "utf8quartz"),
            ["bounded"]
        );
        assert_eq!(
            utf8_store
                .concept_documentation_stats()
                .unwrap()
                .size_omitted,
            1
        );
        let utf8_connection = rusqlite::Connection::open(&utf8_db).unwrap();
        let document_bytes: i64 = utf8_connection
            .query_row(
                "SELECT length(CAST(documentation_search AS BLOB))
                 FROM symbol_concepts WHERE documentation_search <> ''",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(document_bytes <= 512);
        drop(utf8_connection);
        fs::remove_dir_all(&utf8_dir).ok();

        let (aggregate_dir, aggregate_db) = setup("concept_documentation_aggregate");
        let alpha_word = |mut value: usize| {
            let mut word = String::from("w");
            for _ in 0..7 {
                word.push((b'a' + (value % 26) as u8) as char);
                value /= 26;
            }
            word
        };
        let mut source = String::new();
        for symbol in 0..150usize {
            source.push_str(&format!("/** aggregatequartz{symbol} "));
            for term in 0..48usize {
                source.push_str(&alpha_word(symbol * 64 + term));
                source.push(' ');
            }
            source.push_str(&format!("*/\nfunction item_{symbol}() {{}}\n"));
        }
        fs::write(aggregate_dir.join("aggregate.js"), source).unwrap();
        let mut aggregate_store = Store::open(&aggregate_db).unwrap();
        Indexer::new(&aggregate_dir)
            .index_all(&mut aggregate_store, true)
            .unwrap();
        let stats = aggregate_store.concept_documentation_stats().unwrap();
        assert!(stats.indexed_documents > 0 && stats.indexed_documents < 150);
        assert_eq!(
            stats.size_omitted,
            150u32.saturating_sub(stats.indexed_documents)
        );
        assert_eq!(
            documentation_matches(&aggregate_store, "aggregatequartz0"),
            ["item_0"]
        );
        assert!(documentation_matches(&aggregate_store, "aggregatequartz149").is_empty());
        fs::remove_dir_all(&aggregate_dir).ok();
    }

    #[test]
    fn concept_documentation_comment_edit_rename_delete_and_failed_commit_are_atomic() {
        let (dir, db) = setup("concept_documentation_lifecycle");
        let original = dir.join("original.py");
        fs::write(
            &original,
            "def handler():\n    \"\"\"oldquartz behavior\"\"\"\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, true).unwrap();
        assert_eq!(documentation_matches(&store, "oldquartz"), ["handler"]);

        fs::write(
            &original,
            "def handler():\n    \"\"\"watchquartz behavior\"\"\"\n",
        )
        .unwrap();
        indexer.index_one(&mut store, &original).unwrap();
        assert!(documentation_matches(&store, "oldquartz").is_empty());
        assert_eq!(documentation_matches(&store, "watchquartz"), ["handler"]);

        let renamed = dir.join("renamed.py");
        fs::rename(&original, &renamed).unwrap();
        indexer.index_all(&mut store, false).unwrap();
        let renamed_hits = store.search_concepts("\"watchquartz\"", 10).unwrap();
        assert_eq!(renamed_hits.len(), 1);
        assert_eq!(renamed_hits[0].path, "renamed.py");

        fs::remove_file(&renamed).unwrap();
        indexer.index_all(&mut store, false).unwrap();
        assert!(documentation_matches(&store, "watchquartz").is_empty());

        let failed = dir.join("failed.py");
        fs::write(
            &failed,
            "def failed():\n    \"\"\"stablequartz behavior\"\"\"\n",
        )
        .unwrap();
        indexer.index_all(&mut store, true).unwrap();
        fs::write(
            &failed,
            "def failed():\n    \"\"\"unstablequartz behavior\"\"\"\n",
        )
        .unwrap();
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_concept_documentation_commit
                 BEFORE INSERT ON symbols
                 WHEN new.file_path = 'failed.py' BEGIN
                     SELECT RAISE(ABORT, 'forced documentation commit failure');
                 END;",
            )
            .unwrap();
        drop(connection);
        assert!(indexer.index_one(&mut store, &failed).is_err());
        assert!(!store.concept_contract_current().unwrap());
        assert_eq!(
            crate::query_service::build_concept_current_with_tests(
                &mut store,
                "stablequartz",
                10,
                false
            ),
            Err(crate::queries::ConceptError::IndexStale)
        );
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch("DROP TRIGGER fail_concept_documentation_commit")
            .unwrap();
        drop(connection);
        indexer.index_all(&mut store, true).unwrap();
        assert!(documentation_matches(&store, "stablequartz").is_empty());
        assert_eq!(documentation_matches(&store, "unstablequartz"), ["failed"]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn incremental_skips_unchanged_files() {
        let (dir, db) = setup("skips_unchanged");
        fs::write(dir.join("a.py"), "def foo(): pass\n").unwrap();
        fs::write(dir.join("b.py"), "def bar(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);

        let first = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(first.files_indexed, 2, "first run should index both files");
        assert_eq!(first.files_unchanged, 0);
        assert!(!first.extractor_contract_rebuilt);

        let second = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(second.files_indexed, 0, "no changes → nothing re-indexed");
        assert_eq!(
            second.files_unchanged, 2,
            "both files should be marked unchanged"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn incremental_reindexes_content_with_an_older_mtime() {
        let (dir, db) = setup("reindexes_older_mtime");
        let source = dir.join("a.py");
        fs::write(&source, "def original(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        assert!(store
            .symbols_in_file("a.py")
            .unwrap()
            .iter()
            .any(|symbol| symbol.name == "original"));

        fs::write(&source, "def restored(): pass\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();

        let refreshed = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(refreshed.files_indexed, 1);
        assert_eq!(refreshed.files_unchanged, 0);
        let symbols = store.symbols_in_file("a.py").unwrap();
        assert!(symbols.iter().any(|symbol| symbol.name == "restored"));
        assert!(!symbols.iter().any(|symbol| symbol.name == "original"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cancellation_stops_indexing_before_derived_state_changes() {
        let (dir, db) = setup("cancel_before_index");
        fs::write(dir.join("a.py"), "def foo(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        fs::write(dir.join("b.py"), "def bar(): pass\n").unwrap();

        store.cancel_handle().cancel();
        let error = indexer.index_all(&mut store, false).unwrap_err();
        assert!(matches!(error, IndexError::Cancelled));
        assert_eq!(
            store.take_interrupt_source(),
            Some(crate::store::InterruptSource::Cancel)
        );
        assert_eq!(store.file_count().unwrap(), 1);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn force_reindexes_everything() {
        let (dir, db) = setup("force_reindex");
        fs::write(dir.join("a.py"), "def foo(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);

        indexer.index_all(&mut store, false).unwrap();
        let forced = indexer.index_all(&mut store, true).unwrap();
        assert_eq!(forced.files_indexed, 1, "force should re-parse");
        assert_eq!(forced.files_unchanged, 0);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cancelled_forced_rebuild_leaves_concept_contract_dirty() {
        let (dir, db) = setup("cancel_forced_concept_rebuild");
        fs::write(dir.join("a.py"), "def alpha_handler(): pass\n").unwrap();
        fs::write(dir.join("b.py"), "def beta_handler(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, false).unwrap();
        assert!(store.concept_contract_current().unwrap());
        drop(store);

        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute(
                "UPDATE symbol_concepts SET name_search = 'corrupted'
                 WHERE symbol_id = (SELECT MIN(symbol_id) FROM symbol_concepts)",
                [],
            )
            .unwrap();
        drop(connection);

        let mut store = Store::open(&db).unwrap();
        assert!(store.concept_contract_current().unwrap());
        let cancel = store.cancel_handle();
        let indexer = Indexer::new(&dir).with_after_file_commit(move || cancel.cancel());
        let error = indexer.index_all(&mut store, true).unwrap_err();
        assert!(matches!(error, IndexError::Cancelled));
        assert_eq!(
            store.take_interrupt_source(),
            Some(crate::store::InterruptSource::Cancel)
        );
        assert!(!store.concept_contract_current().unwrap());
        drop(store);

        let mut custom = Store::open_for_serve(&db, None).unwrap();
        assert_eq!(
            crate::query_service::build_concept_current_with_tests(
                &mut custom,
                "handler",
                10,
                false
            ),
            Err(crate::queries::ConceptError::IndexStale)
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn touching_a_file_triggers_reindex() {
        let (dir, db) = setup("touch_reindex");
        let a = dir.join("a.py");
        let b = dir.join("b.py");
        fs::write(&a, "def foo(): pass\n").unwrap();
        fs::write(&b, "def bar(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();

        // Bump a.py mtime 10s into the future — bypasses second-resolution issues.
        let f = fs::File::options().write(true).open(&a).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();

        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_indexed, 1, "only a.py should re-index");
        assert_eq!(stats.files_unchanged, 1, "b.py should be unchanged");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleted_files_get_purged() {
        let (dir, db) = setup("delete_purge");
        let a = dir.join("a.py");
        let b = dir.join("b.py");
        fs::write(&a, "def foo(): pass\n").unwrap();
        fs::write(&b, "def bar(): pass\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();

        fs::remove_file(&b).unwrap();

        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_purged, 1, "b.py should be purged from index");
        assert_eq!(stats.files_unchanged, 1, "a.py should be unchanged");

        let remaining: Vec<String> = store.indexed_paths().unwrap();
        assert!(!remaining.iter().any(|p| p.ends_with("b.py")));
        assert!(remaining.iter().any(|p| p.ends_with("a.py")));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn project_history_indexes_only_durable_workflow_artifacts() {
        let (dir, db) = setup("project_history");
        let task_dir = dir.join(".mastermind/tasks/001-auth-boundary");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(
            dir.join("CONTEXT.md"),
            "# Context\n\nDecision: auth is enforced at admission.\n",
        )
        .unwrap();
        fs::write(
            dir.join("CONTEXT-archive-2025.md"),
            "# Archived context\n\nThe legacy gateway owned token exchange.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".mastermind/tasks/_lessons.md"),
            "# Lessons\n\nA middleware-only guard was bypassed.\n",
        )
        .unwrap();
        fs::write(
            dir.join(".mastermind/tasks/099-legacy-flat.md"),
            "# Legacy flat spec\n\nDeprecated routing experiment.\n",
        )
        .unwrap();
        fs::write(
            task_dir.join("spec.md"),
            "# Harden admission\n\nEnforce authorization before reads.\n",
        )
        .unwrap();
        fs::write(
            task_dir.join("executor-report.md"),
            "# Executor report\n\nAuthorization gate wired to raw admission.\n",
        )
        .unwrap();
        fs::write(
            task_dir.join("audit.md"),
            "# Audit\n\nVerified the runtime boundary.\n",
        )
        .unwrap();
        let adr_dir = dir.join("docs/adr/accepted");
        fs::create_dir_all(&adr_dir).unwrap();
        fs::write(
            adr_dir.join("004-storage.md"),
            "# Storage boundary\n\nThe ledger owns durable payment state.\n",
        )
        .unwrap();
        fs::write(adr_dir.join("draft.txt"), "not a durable Markdown ADR\n").unwrap();
        let releases_dir = dir.join(".mastermind/releases");
        fs::create_dir_all(&releases_dir).unwrap();
        fs::write(
            releases_dir.join("001-auth-boundary.md"),
            "# Release\n\nAdmission authorization is now enforced.\n",
        )
        .unwrap();
        let noncanonical_releases = releases_dir.join(".noncanonical");
        fs::create_dir_all(&noncanonical_releases).unwrap();
        fs::write(
            noncanonical_releases.join("experiment-deadbeef.md"),
            "# Release\n\nNested experimental release evidence.\n",
        )
        .unwrap();
        fs::write(
            task_dir.join("release-notes.md"),
            vec![b'x'; (MAX_HISTORY_ARTIFACT_SIZE + 1) as usize],
        )
        .unwrap();
        fs::write(task_dir.join("notes.md"), "private scratch phrase\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.history_entries_indexed, 9);
        assert_eq!(stats.task_specs_indexed, 1);
        assert_eq!(stats.history_entries_skipped, 1);
        assert!(!stats.history_entries_truncated);
        assert_eq!(store.project_history_count().unwrap(), 9);
        assert_eq!(
            store
                .search_project_history("authorization before reads", Some("task_spec"), 10)
                .unwrap()
                .len(),
            1
        );
        assert!(store
            .search_project_history("deprecated routing experiment", Some("task_spec"), 10)
            .unwrap()
            .is_empty());
        let lesson = store
            .search_project_history("middleware bypassed", Some("lesson"), 10)
            .unwrap();
        assert_eq!(lesson.len(), 1);
        assert!(store
            .search_project_history("private scratch", None, 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .search_project_history("legacy gateway", Some("context"), 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .search_project_history("Admission authorization", Some("release_notes"), 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .search_project_history("experimental release evidence", Some("release_notes"), 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .search_project_history("durable payment state", Some("architecture_decision"), 10,)
                .unwrap()
                .len(),
            1
        );

        fs::remove_file(task_dir.join("audit.md")).unwrap();
        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.history_entries_indexed, 8);
        assert!(store
            .search_project_history("runtime boundary", Some("audit"), 10)
            .unwrap()
            .is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn markdown_docs_sections_are_searchable_and_refresh_on_edit() {
        let (dir, db) = setup("markdown_docs_sections");
        fs::create_dir_all(dir.join("docs/guide")).unwrap();
        fs::write(
            dir.join("README.md"),
            "# Overview\n\nRepository entrance.\n",
        )
        .unwrap();
        fs::write(
            dir.join("docs/guide/runtime.md"),
            "# Guide\n\n## Runtime\nExact runtime boundary.\n\n## Delivery\nRelease lane.\n",
        )
        .unwrap();
        fs::write(
            dir.join("docs/guide/private.md"),
            "# Example\napi_key = verysecretvalue\n",
        )
        .unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.history_entries_skipped, 1);
        let hits = store
            .search_document_sections("runtime boundary", 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "docs/guide/runtime.md");
        assert_eq!(hits[0].heading, "Guide > Runtime");
        assert_eq!((hits[0].start_line, hits[0].end_line), (3, 5));
        assert!(store
            .search_project_history("runtime boundary", None, 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .search_document_sections("repository entrance", 10)
                .unwrap()[0]
                .path,
            "README.md"
        );
        assert!(store
            .search_document_sections("verysecretvalue", 10)
            .unwrap()
            .is_empty());

        fs::write(
            dir.join("docs/guide/runtime.md"),
            "# Guide\n\n## Runtime\nNew contract wording.\n",
        )
        .unwrap();
        assert_eq!(
            indexer.project_history_freshness(&store).unwrap(),
            ProjectHistoryFreshness::Stale
        );
        indexer.index_project_history(&mut store).unwrap();
        assert!(store
            .search_document_sections("runtime boundary", 10)
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .search_document_sections("contract wording", 10)
                .unwrap()
                .len(),
            1
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn project_history_titles_ignore_markdown_examples() {
        let body = "---\n# Metadata title\n---\n~~~markdown\n# Example title\n~~~\n> # Quoted title\n# Durable title\n";

        assert_eq!(extract_spec_title(body, "fallback.md"), "Durable title");
        assert_eq!(
            extract_spec_title("```markdown\n# Example only\n```\n", "fallback.md"),
            "fallback"
        );
    }

    #[test]
    fn jsx_files_indexed_as_javascript() {
        // MCP uses the javascript language filter for both .js and .jsx.
        let (dir, db) = setup("jsx_as_js");
        fs::write(
            dir.join("App.jsx"),
            "export function App() { return null; }\n",
        )
        .unwrap();

        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, false).unwrap();

        // Must be reachable through a `language: "javascript"` filter.
        let js_files = store.files_under(None, Some("javascript")).unwrap();
        assert!(
            js_files.iter().any(|f| f.path.ends_with("App.jsx")),
            "App.jsx should be found under language=javascript"
        );

        // Nothing should remain under the bogus "jsx" language.
        let jsx_files = store.files_under(None, Some("jsx")).unwrap();
        assert!(
            jsx_files.is_empty(),
            "no file should be stored under language=jsx"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn index_all_stamps_canonical_root_and_content_sha256() {
        let (dir, db) = setup("impact_snapshot_metadata");
        let bytes = b"def value():\n    return 1\n";
        fs::write(dir.join("app.py"), bytes).unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&dir).index_all(&mut store, true).unwrap();
        assert_eq!(
            store.meta_value("index_root").unwrap().as_deref(),
            Some(dir.canonicalize().unwrap().to_string_lossy().as_ref())
        );
        assert_eq!(
            store.file_content_sha256("app.py").unwrap().as_deref(),
            Some(crate::hex::sha256(bytes).as_str())
        );
        fs::remove_dir_all(&dir).ok();
    }

    // APFS rejects invalid UTF-8 directory names before the binding code runs.
    #[cfg(target_os = "linux")]
    #[test]
    fn index_binding_rejects_a_non_utf8_repository_root() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let parent = tempfile::tempdir().unwrap();
        let root = parent
            .path()
            .join(OsString::from_vec(b"repository-\xff".to_vec()));
        fs::create_dir(&root).unwrap();
        let store = Store::open(parent.path().join("index.db")).unwrap();

        let error = Indexer::new(&root)
            .bind_or_validate_index_root(&store)
            .unwrap_err();

        assert!(matches!(error, IndexError::Other(_)));
        assert!(error.to_string().contains("not valid UTF-8"));
        assert!(store.meta_value("index_root").unwrap().is_none());
    }

    #[test]
    fn index_all_refuses_to_retarget_an_existing_database() {
        let (indexed_root, db) = setup("root_identity_source");
        fs::write(indexed_root.join("app.py"), "def source(): pass\n").unwrap();
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&indexed_root)
            .index_all(&mut store, false)
            .unwrap();

        let (requested_root, _) = setup("root_identity_target");
        fs::write(requested_root.join("app.py"), "def target(): pass\n").unwrap();
        let error = Indexer::new(&requested_root)
            .index_all(&mut store, false)
            .unwrap_err();
        assert!(error.to_string().contains("index belongs to"));
        assert_eq!(
            store.meta_value("index_root").unwrap().as_deref(),
            Some(
                indexed_root
                    .canonicalize()
                    .unwrap()
                    .to_string_lossy()
                    .as_ref()
            )
        );

        fs::remove_dir_all(indexed_root).ok();
        fs::remove_dir_all(requested_root).ok();
    }

    #[test]
    fn extractor_contract_mismatch_forces_a_full_reindex() {
        let (dir, db) = setup("extractor_contract");
        fs::write(dir.join("app.py"), "def current(): pass\n").unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);

        indexer.index_all(&mut store, false).unwrap();
        store
            .set_meta(EXTRACTOR_CONTRACT_META_KEY, "obsolete-contract")
            .unwrap();

        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_indexed, 1);
        assert_eq!(stats.files_unchanged, 0);
        assert!(stats.extractor_contract_rebuilt);
        assert!(store.extractor_contract_current().unwrap());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rust_attribute_contract_rebuilds_unchanged_signatures_and_redacts_literals() {
        let (dir, db) = setup("rust_attribute_contract");
        let source = "#[label(note = r#\"TOPSECRET,[value]\"#)]\nfn candidate() {}\n";
        fs::write(dir.join("app.rs"), source).unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        assert_eq!(
            indexer.index_all(&mut store, false).unwrap().files_indexed,
            0
        );

        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute(
                "UPDATE symbols SET signature = 'fn candidate()' WHERE name = 'candidate'",
                [],
            )
            .unwrap();
        drop(connection);
        store
            .set_meta(EXTRACTOR_CONTRACT_META_KEY, "mmcg-extractors-v6")
            .unwrap();
        assert!(!store.extractor_contract_current().unwrap());

        let stats = indexer.index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_indexed, 1);
        assert_eq!(stats.files_unchanged, 0);
        assert!(stats.extractor_contract_rebuilt);
        assert!(store.extractor_contract_current().unwrap());
        let symbols = store.symbols_in_file("app.rs").unwrap();
        let candidate = symbols.iter().find(|s| s.name == "candidate").unwrap();
        assert_eq!(candidate.line_start, 2);
        assert_eq!(candidate.decorators.as_deref(), Some(",label,"));
        assert_eq!(
            candidate.signature.as_deref(),
            Some("#[label(note = r#\"TOPSECRET,[value]\"#)] fn candidate()")
        );
        assert!(!store
            .search_concepts("\"candidate\"", 10)
            .unwrap()
            .is_empty());
        assert!(store
            .search_concepts("\"topsecret\"", 10)
            .unwrap()
            .is_empty());
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn python_decorator_contract_rebuilds_signatures_and_preserves_redacted_types() {
        let (dir, db) = setup("python_decorator_contract");
        let source = r#"@repeat(8 // 2)
@label('TOPSECRET,other')
@raw(r"before\"TOPSECRET")
@keyword(value='TOPSECRET,other', raw=r"before\"TOPSECRET")
def candidate(value: ImportantType) -> ResultType:
    return value

@label("public") # TOPSECRET
def commented(value: OtherType) -> FinalType:
    return value
"#;
        fs::write(dir.join("app.py"), source).unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        assert_eq!(
            indexer.index_all(&mut store, false).unwrap().files_indexed,
            0
        );

        let connection = rusqlite::Connection::open(&db).unwrap();
        connection.execute(
            "UPDATE symbols SET signature = 'def candidate(value: ImportantType) -> ResultType' WHERE name = 'candidate'",
            [],
        ).unwrap();
        drop(connection);
        for old_contract in ["mmcg-extractors-v7", "mmcg-extractors-v8"] {
            store
                .set_meta(EXTRACTOR_CONTRACT_META_KEY, old_contract)
                .unwrap();
            assert!(!store.extractor_contract_current().unwrap());
            let stats = indexer.index_all(&mut store, false).unwrap();
            assert!(stats.extractor_contract_rebuilt);
            assert_eq!(stats.files_indexed, 1);
            assert_eq!(stats.files_unchanged, 0);
            assert!(store.extractor_contract_current().unwrap());
        }
        let symbols = store.symbols_in_file("app.py").unwrap();
        let candidate = symbols.iter().find(|s| s.name == "candidate").unwrap();
        assert_eq!(candidate.line_start, 5);
        assert_eq!(
            candidate.decorators.as_deref(),
            Some(",repeat,label,raw,keyword,")
        );
        assert_eq!(
            candidate.signature.as_deref(),
            Some(
                r#"@repeat(8 // 2)
@label('TOPSECRET,other')
@raw(r"before\"TOPSECRET")
@keyword(value='TOPSECRET,other', raw=r"before\"TOPSECRET")
def candidate(value: ImportantType) -> ResultType"#
            )
        );
        for query in ["\"importanttype\"", "\"resulttype\""] {
            let hits = store.search_concepts(query, 10).unwrap();
            assert!(
                hits.iter().any(|hit| hit.name == "candidate"
                    && hit.path == "app.py"
                    && hit.signature_matched),
                "{query}: {hits:?}"
            );
        }
        for query in ["\"othertype\"", "\"finaltype\""] {
            let hits = store.search_concepts(query, 10).unwrap();
            assert!(
                hits.iter()
                    .any(|hit| hit.name == "commented" && hit.signature_matched),
                "{query}: {hits:?}"
            );
        }
        assert!(store
            .search_concepts("\"topsecret\"", 10)
            .unwrap()
            .is_empty());
        store
            .set_meta(
                crate::store::CONCEPT_NORMALIZATION_META_KEY,
                "mmcg-concepts-v2",
            )
            .unwrap();
        assert!(store.extractor_contract_current().unwrap());
        assert!(!store.concept_contract_current().unwrap());
        let stats = indexer.index_all(&mut store, false).unwrap();
        assert!(stats.concept_contract_rebuilt);
        assert!(!stats.extractor_contract_rebuilt);
        assert_eq!(stats.files_indexed, 1);
        assert!(store.concept_contract_current().unwrap());
        assert!(store
            .search_concepts("\"topsecret\"", 10)
            .unwrap()
            .is_empty());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn frozen_v3_partial_and_successful_writes_cannot_leave_concepts_falsely_current() {
        for old_run_completed in [false, true] {
            let suffix = if old_run_completed {
                "complete"
            } else {
                "cancelled"
            };
            let (dir, db) = setup(&format!("concept_old_writer_{suffix}"));
            fs::write(dir.join("app.py"), "def current_handler(): pass\n").unwrap();
            let mut store = Store::open(&db).unwrap();
            let indexer = Indexer::new(&dir);
            indexer.index_all(&mut store, false).unwrap();
            assert!(store.concept_contract_current().unwrap());
            drop(store);

            // Frozen schema-v7/v3 behavior: replace one file's graph rows but
            // do not know about symbol_concepts. A cancelled run leaves the
            // future extractor marker untouched; a successful old run stamps
            // v3. Persistent schema-v7 triggers must dirty concepts in both.
            let connection = rusqlite::Connection::open(&db).unwrap();
            connection
                .execute_batch("PRAGMA foreign_keys = ON; BEGIN")
                .unwrap();
            connection
                .execute("DELETE FROM symbols WHERE file_path = 'app.py'", [])
                .unwrap();
            connection
                .execute(
                    "INSERT INTO symbols(name, kind, file_path, line_start, line_end)
                     VALUES ('legacy_secret', 'function', 'app.py', 1, 1)",
                    [],
                )
                .unwrap();
            if old_run_completed {
                connection
                    .execute(
                        "INSERT INTO meta(key, value) VALUES (?1, 'mmcg-extractors-v3')
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        [EXTRACTOR_CONTRACT_META_KEY],
                    )
                    .unwrap();
            }
            connection.execute_batch("COMMIT").unwrap();
            drop(connection);

            let mut store = Store::open(&db).unwrap();
            assert!(!store.concept_contract_current().unwrap());
            assert_eq!(
                store.extractor_contract_current().unwrap(),
                !old_run_completed
            );
            let stats = indexer.index_all(&mut store, false).unwrap();
            assert!(stats.concept_contract_rebuilt);
            assert_eq!(stats.extractor_contract_rebuilt, old_run_completed);
            assert!(store.concept_contract_current().unwrap());
            assert!(store.extractor_contract_current().unwrap());
            assert_eq!(
                store.concept_count().unwrap(),
                store.symbol_count().unwrap()
            );
            assert!(store.search_concepts("\"legacy\"", 10).unwrap().is_empty());
            assert!(!store.search_concepts("\"current\"", 10).unwrap().is_empty());

            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn deleted_path_purge_failure_is_fatal_and_cannot_stamp_concepts_current() {
        let (dir, db) = setup("concept_purge_failure");
        fs::write(dir.join("keep.py"), "def keep(): pass\n").unwrap();
        fs::write(dir.join("deleted.py"), "def stale_secret(): pass\n").unwrap();
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_all(&mut store, false).unwrap();
        drop(store);

        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_deleted_file_purge
                 BEFORE DELETE ON files
                 WHEN old.path = 'deleted.py' BEGIN
                     INSERT INTO missing_concept_purge_sink(value)
                     VALUES (old.path);
                 END;",
            )
            .unwrap();
        drop(connection);
        fs::remove_file(dir.join("deleted.py")).unwrap();

        let mut store = Store::open(&db).unwrap();
        assert!(store.concept_schema_objects_current().unwrap());
        assert!(store.concept_contract_current().unwrap());
        let error = indexer.index_all(&mut store, false).unwrap_err();
        assert!(error.to_string().contains("missing_concept_purge_sink"));
        assert!(!store.concept_contract_current().unwrap());
        assert!(store
            .indexed_paths()
            .unwrap()
            .contains(&"deleted.py".to_string()));
        assert!(!store.search_concepts("\"stale\"", 10).unwrap().is_empty());

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn schema_rebuild_allows_in_place_reindex() {
        let (dir, db) = setup("schema_rebuild_in_place");
        fs::write(dir.join("app.py"), "def current(): pass\n").unwrap();
        {
            let mut store = Store::open(&db).unwrap();
            Indexer::new(&dir).index_all(&mut store, false).unwrap();
            store.set_meta("schema_version", "6").unwrap();
        }

        let mut store = Store::open(&db).unwrap();
        assert_eq!(store.file_count().unwrap(), 0);
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_indexed, 1);
        assert_eq!(store.file_count().unwrap(), 1);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn binary_and_oversized_sources_are_rejected_without_failing_the_run() {
        let (dir, db) = setup("source_admission");
        fs::write(dir.join("good.rs"), "pub fn good() {}\n").unwrap();
        fs::write(dir.join("binary.rs"), b"pub fn hidden() {}\0payload").unwrap();
        let large = fs::File::create(dir.join("large.rs")).unwrap();
        large.set_len(MAX_INDEXABLE_FILE_SIZE + 1).unwrap();

        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();

        assert_eq!(stats.files_indexed, 1);
        assert_eq!(stats.files_skipped_binary, 1);
        assert_eq!(stats.files_skipped_too_large, 1);
        assert_eq!(stats.skipped_binary_paths, vec!["binary.rs"]);
        assert_eq!(stats.skipped_too_large_paths, vec!["large.rs"]);
        assert_eq!(stats.files_failed, 0);
        assert_eq!(store.indexed_paths().unwrap(), vec!["good.rs"]);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tracked_ignored_source_is_indexed_but_untracked_ignored_source_is_not() {
        let (dir, db) = setup("tracked_ignored_source");
        fs::write(dir.join(".gitignore"), "*.rs\n").unwrap();
        fs::write(dir.join("tracked.rs"), "pub fn tracked() {}\n").unwrap();
        fs::write(dir.join("untracked.rs"), "pub fn untracked() {}\n").unwrap();
        git(&dir, &["init", "-q", "--initial-branch=main"]);
        git(&dir, &["add", "-f", ".gitignore", "tracked.rs"]);

        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();

        assert_eq!(stats.files_indexed, 1);
        assert_eq!(store.indexed_paths().unwrap(), vec!["tracked.rs"]);
        let mut matcher = SourceMatcher::new(&dir);
        assert!(!matcher.is_ignored(&dir.join("tracked.rs"), false));
        assert!(matcher.is_ignored(&dir.join("untracked.rs"), false));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tracked_inventory_retains_a_missing_source_path() {
        let (dir, db) = setup("tracked_missing_source");
        fs::write(dir.join("missing.rs"), "pub fn missing() {}\n").unwrap();
        git(&dir, &["init", "-q", "--initial-branch=main"]);
        git(&dir, &["add", "missing.rs"]);
        fs::remove_file(dir.join("missing.rs")).unwrap();

        assert_eq!(
            tracked_relative_paths(&dir).unwrap(),
            [PathBuf::from("missing.rs")]
        );
        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_failed, 0);
        assert!(store.extractor_contract_current().unwrap());
        assert!(store.indexed_paths().unwrap().is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn tracked_inventory_rejects_backslash_path_aliases() {
        let (dir, db) = setup("tracked_backslash_alias");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/pay.rs"), "pub fn canonical() {}\n").unwrap();
        fs::write(dir.join("src\\pay.rs"), "pub fn alias() {}\n").unwrap();
        git(&dir, &["init", "-q", "--initial-branch=main"]);
        git(&dir, &["add", "-A"]);

        assert!(matches!(
            tracked_relative_paths(&dir),
            Err(crate::git::WorkingTreeDiffError::IndexStale)
        ));
        let mut store = Store::open(&db).unwrap();
        assert!(matches!(
            Indexer::new(&dir).index_all(&mut store, false),
            Err(IndexError::SnapshotChanged)
        ));
        assert!(store.indexed_paths().unwrap().is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_candidate_cap_counts_only_sources() {
        let (dir, _db) = setup("candidate_cap_counts_sources");
        fs::write(dir.join("one.py"), "def one(): pass\n").unwrap();
        for index in 0..5 {
            fs::write(dir.join(format!("notes-{index}.txt")), "text\n").unwrap();
        }
        git(&dir, &["init", "-q", "--initial-branch=main"]);
        let root = RootCapability::open(&dir).unwrap();
        let inventory = source_candidates_bounded(&root, 2, ReadControl::default()).unwrap();
        assert_eq!(
            (inventory.sources.len(), inventory.other_files.count),
            (1, 5)
        );
        for index in 0..2 {
            fs::write(dir.join(format!("more-{index}.py")), "def more(): pass\n").unwrap();
        }
        assert!(matches!(
            source_candidates_bounded(&root, 2, ReadControl::default()),
            Err(IndexError::LimitExceeded {
                dimension: "source_candidates",
                cap: 2
            })
        ));
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn tracked_inventory_skips_unportable_non_source_files() {
        let (dir, db) = setup("tracked_backslash_non_source");
        fs::write(dir.join("good.rs"), "pub fn good() {}\n").unwrap();
        fs::write(dir.join("allure-results\\executor.json"), "{}\n").unwrap();
        git(&dir, &["init", "-q", "--initial-branch=main"]);
        git(&dir, &["add", "-A"]);

        assert_eq!(
            tracked_relative_paths(&dir).unwrap(),
            [PathBuf::from("good.rs")]
        );
        let root = RootCapability::open(&dir).unwrap();
        assert_eq!(
            source_candidates_bounded(&root, 10, ReadControl::default())
                .unwrap()
                .sources,
            vec![root.canonical_root().join("good.rs")]
        );
        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_indexed, 1);
        assert_eq!(stats.files_failed, 0);
        assert_eq!(store.indexed_paths().unwrap(), vec!["good.rs"]);
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn tracked_inventory_rejects_non_utf8_source_paths() {
        use std::os::unix::ffi::OsStringExt;

        let (dir, _db) = setup("tracked_non_utf8_source");
        git(&dir, &["init", "-q", "--initial-branch=main"]);
        let path = dir.join(std::ffi::OsString::from_vec(b"invalid-\xff.rs".to_vec()));
        fs::write(path, "pub fn hidden() {}\n").unwrap();
        git(&dir, &["add", "-A"]);

        assert!(matches!(
            tracked_relative_paths(&dir),
            Err(crate::git::WorkingTreeDiffError::IndexStale)
        ));
        assert!(matches!(
            source_candidates(&dir, ReadControl::default()),
            Err(IndexError::SnapshotChanged)
        ));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn utf16le_source_with_bom_is_decoded_and_indexed() {
        let (dir, db) = setup("utf16le_source");
        let mut bytes = vec![0xff, 0xfe];
        for unit in "int unicode_source() { return 1; }\r\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        fs::write(dir.join("unicode.cpp"), bytes).unwrap();

        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();

        assert_eq!(stats.files_skipped_binary, 0);
        assert_eq!(stats.files_indexed, 1);
        assert!(store
            .search_symbols("unicode_source", Some("function"), Some("cpp"))
            .unwrap()
            .iter()
            .any(|symbol| symbol.file_path == "unicode.cpp"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn source_extensions_are_matched_case_insensitively() {
        let (dir, db) = setup("case_insensitive_extensions");
        fs::write(dir.join("Legacy.CPP"), "int LegacyEntry() { return 0; }\n").unwrap();

        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();

        assert_eq!(stats.files_indexed, 1);
        assert_eq!(store.indexed_paths().unwrap(), vec!["Legacy.CPP"]);
        assert_eq!(
            store
                .search_symbols("LegacyEntry", Some("function"), Some("cpp"))
                .unwrap()
                .len(),
            1
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn python_type_stubs_are_indexed_as_python() {
        let (dir, db) = setup("python_type_stub");
        fs::write(
            dir.join("contracts.pyi"),
            "class Service:\n    def execute(self, value: int) -> str: ...\n",
        )
        .unwrap();

        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();
        assert_eq!(stats.files_indexed, 1);
        assert!(store
            .search_symbols("Service", Some("class"), Some("python"))
            .unwrap()
            .iter()
            .any(|symbol| symbol.file_path == "contracts.pyi"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn source_walk_and_watcher_matcher_share_gitignore_rules() {
        let (dir, _db) = setup("gitignore");
        let dir = dir.canonicalize().unwrap();
        let generated = dir.join("generated/ignored.rs");
        let kept = dir.join("src/kept.rs");
        let nested_ignored = dir.join("nested/ignored.rs");
        let nested_kept = dir.join("nested/kept.rs");
        fs::create_dir_all(generated.parent().unwrap()).unwrap();
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::create_dir_all(nested_ignored.parent().unwrap()).unwrap();
        fs::write(dir.join(".gitignore"), "generated/\n").unwrap();
        fs::write(dir.join("nested/.gitignore"), "*.rs\n!kept.rs\n").unwrap();
        fs::write(&generated, "pub fn ignored() {}\n").unwrap();
        fs::write(&kept, "pub fn kept() {}\n").unwrap();
        fs::write(&nested_ignored, "pub fn ignored() {}\n").unwrap();
        fs::write(&nested_kept, "pub fn kept() {}\n").unwrap();

        let candidates = source_candidates(&dir, ReadControl::default())
            .unwrap()
            .sources;
        assert!(!candidates.contains(&generated));
        assert!(candidates.contains(&kept));
        assert!(!candidates.contains(&nested_ignored));
        assert!(candidates.contains(&nested_kept));

        let mut matcher = SourceMatcher::new(&dir);
        assert!(matcher.is_ignored(&generated, false));
        assert!(!matcher.is_ignored(&kept, false));
        assert!(matcher.is_ignored(&nested_ignored, false));
        assert!(!matcher.is_ignored(&nested_kept, false));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn indexing_more_than_one_parse_batch_commits_every_file() {
        let (dir, db) = setup("bounded_batches");
        for index in 0..=PARSE_BATCH_SIZE {
            fs::write(
                dir.join(format!("source_{index}.rs")),
                format!("pub fn source_{index}() {{}}\n"),
            )
            .unwrap();
        }

        let mut store = Store::open(&db).unwrap();
        let stats = Indexer::new(&dir).index_all(&mut store, false).unwrap();

        assert_eq!(stats.files_indexed as usize, PARSE_BATCH_SIZE + 1);
        assert_eq!(stats.files_failed, 0);
        assert_eq!(store.indexed_paths().unwrap().len(), PARSE_BATCH_SIZE + 1);

        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn source_admission_rejects_symlink_and_fifo_without_following() {
        use std::os::unix::fs::symlink;

        let (dir, _db) = setup("source_admission_nofollow");
        let outside = env::temp_dir().join(format!(
            "mmcg-source-admission-outside-{}",
            std::process::id()
        ));
        fs::write(&outside, "fn secret() {}\n").unwrap();
        let linked = dir.join("linked.rs");
        symlink(&outside, &linked).unwrap();
        assert!(source_admission_controlled(&dir, &linked, ReadControl::default()).is_err());

        let fifo = dir.join("pipe.rs");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        assert!(source_admission_controlled(&dir, &fifo, ReadControl::default()).is_err());
        fs::remove_file(outside).ok();
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auto_refresh_candidate_limit_is_fail_closed() {
        let (dir, _db) = setup("auto_refresh_candidate_limit");
        git(&dir, &["init"]);
        fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        fs::write(dir.join("b.rs"), "fn b() {}\n").unwrap();
        git(&dir, &["add", "a.rs", "b.rs"]);
        let db = dir.join(".mastermind/mmcg.db");
        let mut store = Store::open(&db).unwrap();
        let error = Indexer::new(&dir)
            .index_all_with_limits(
                &mut store,
                false,
                IndexLimits {
                    source_candidates: Some(1),
                    source_declared_bytes: Some(u64::MAX),
                },
            )
            .unwrap_err();
        assert!(matches!(
            error,
            IndexError::LimitExceeded {
                dimension: "source_candidates",
                cap: 1
            }
        ));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auto_refresh_aggregate_limit_is_fail_closed() {
        let (dir, _db) = setup("auto_refresh_aggregate_limit");
        git(&dir, &["init"]);
        fs::write(dir.join("a.rs"), "fn a() {}\n").unwrap();
        git(&dir, &["add", "a.rs"]);
        let db = dir.join(".mastermind/mmcg.db");
        let mut store = Store::open(&db).unwrap();
        let error = Indexer::new(&dir)
            .index_all_with_limits(
                &mut store,
                false,
                IndexLimits {
                    source_candidates: Some(100),
                    source_declared_bytes: Some(1),
                },
            )
            .unwrap_err();
        assert!(matches!(
            error,
            IndexError::LimitExceeded {
                dimension: "source_declared_bytes",
                cap: 1
            }
        ));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn automatic_parse_rejects_a_file_replaced_after_aggregate_admission() {
        let (dir, _db) = setup("aggregate_admission_identity");
        let path = dir.join("source.rs");
        fs::write(&path, "pub fn admitted() {}\n").unwrap();
        let root = RootCapability::open(&dir).unwrap();
        let admitted =
            source_admission_with_capability(&root, &path, ReadControl::default()).unwrap();

        fs::write(&path, "pub fn replacement() {\n    let expanded = 1;\n}\n").unwrap();
        let extractor = extractor_for_path(&path).unwrap();
        assert!(matches!(
            parse_one_controlled(
                &path,
                &dir,
                &root,
                admitted.identity,
                extractor.as_ref(),
                ReadControl::default(),
            ),
            Err(IndexError::SnapshotChanged)
        ));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn history_freshness_detects_markdown_only_edit_add_rename_and_delete() {
        let (dir, _db) = setup("history_freshness");
        fs::create_dir_all(dir.join(".mastermind/tasks")).unwrap();
        let context = dir.join("CONTEXT.md");
        fs::write(&context, "# Context\ninitial\n").unwrap();
        let db = dir.join(".mastermind/mmcg.db");
        let mut store = Store::open(&db).unwrap();
        let indexer = Indexer::new(&dir);
        indexer.index_project_history(&mut store).unwrap();
        assert_eq!(
            indexer.project_history_freshness(&store).unwrap(),
            ProjectHistoryFreshness::Fresh
        );

        fs::write(&context, "# Context\nedited\n").unwrap();
        assert_eq!(
            indexer.project_history_freshness(&store).unwrap(),
            ProjectHistoryFreshness::Stale
        );
        indexer.index_project_history(&mut store).unwrap();
        let archive = dir.join("CONTEXT-archive-1.md");
        fs::write(&archive, "# Archive\nadded\n").unwrap();
        assert_eq!(
            indexer.project_history_freshness(&store).unwrap(),
            ProjectHistoryFreshness::Stale
        );
        indexer.index_project_history(&mut store).unwrap();
        let renamed = dir.join("CONTEXT-archive-2.md");
        fs::rename(&archive, &renamed).unwrap();
        assert_eq!(
            indexer.project_history_freshness(&store).unwrap(),
            ProjectHistoryFreshness::Stale
        );
        indexer.index_project_history(&mut store).unwrap();
        fs::remove_file(renamed).unwrap();
        assert_eq!(
            indexer.project_history_freshness(&store).unwrap(),
            ProjectHistoryFreshness::Stale
        );
        fs::remove_dir_all(&dir).ok();
    }
}

/// Helpers exposed to the per-language submodules.
pub(crate) mod common {
    use crate::store::{PendingEdge, PendingFile, PendingSymbol};
    use tree_sitter::Node;

    pub fn push_def(
        pending: &mut PendingFile,
        name: String,
        kind: &str,
        node: &Node,
        signature: Option<String>,
        parent_index: Option<usize>,
    ) -> usize {
        push_def_with_decorators(pending, name, kind, node, signature, parent_index, None)
    }

    /// Like `push_def` but records decorator/attribute names. `decorators` must be
    /// pre-formatted as `,name1,name2,` (leading/trailing commas) so the
    /// `unreferenced` query can match individual names via `LIKE ',name,'`.
    pub fn push_def_with_decorators(
        pending: &mut PendingFile,
        name: String,
        kind: &str,
        node: &Node,
        signature: Option<String>,
        parent_index: Option<usize>,
        decorators: Option<String>,
    ) -> usize {
        pending.symbols.push(PendingSymbol {
            name,
            kind: kind.to_string(),
            line_start: (node.start_position().row + 1) as u32,
            line_end: (node.end_position().row + 1) as u32,
            signature,
            parent_index,
            decorators,
        });
        pending.symbols.len() - 1
    }

    /// When the receiver/namespace is a type (e.g. Rust `SessionStore::new()`),
    /// pass it as `to_type` so `mmcg_callers <Type>` finds these sites.
    pub fn push_call_with_type(
        pending: &mut PendingFile,
        from_index: usize,
        to_name: String,
        to_path: Option<String>,
        to_type: Option<String>,
        line: u32,
    ) {
        pending.edges.push(PendingEdge {
            from_index,
            to_name,
            to_path,
            to_type,
            target_kind: None,
            kind: "calls".to_string(),
            line,
        });
    }

    pub(super) fn push_function_call(
        pending: &mut PendingFile,
        from_index: usize,
        call: &Node,
        source: &[u8],
        leaf_and_path: impl FnOnce(&Node, &[u8]) -> Option<(String, Option<String>, Option<String>)>,
    ) {
        let target = call
            .child_by_field_name("function")
            .and_then(|node| leaf_and_path(&node, source));
        if let Some((name, path, to_type)) = target {
            push_call_with_type(pending, from_index, name, path, to_type, line_of(call));
        }
    }

    pub fn push_import(
        pending: &mut PendingFile,
        module_index: usize,
        to_name: String,
        to_path: Option<String>,
        line: u32,
    ) {
        pending.edges.push(PendingEdge {
            from_index: module_index,
            to_name,
            to_path,
            to_type: None,
            target_kind: None,
            kind: "imports".to_string(),
            line,
        });
    }

    pub fn node_text<'a>(node: &Node, source: &'a [u8]) -> Option<&'a str> {
        node.utf8_text(source).ok()
    }

    pub fn name_field<'a>(node: &Node, source: &'a [u8]) -> Option<&'a str> {
        node.child_by_field_name("name")
            .and_then(|name| node_text(&name, source))
    }

    pub(super) fn documentation_comment_starts_line(source: &[u8], node: &Node) -> bool {
        source[..node.start_byte()]
            .iter()
            .rev()
            .take_while(|&&byte| byte != b'\n')
            .all(u8::is_ascii_whitespace)
    }

    pub(super) fn documentation_nodes_adjacent(source: &[u8], left: &Node, right: &Node) -> bool {
        if right.start_position().row > left.end_position().row.saturating_add(1) {
            return false;
        }
        let Some(gap) = source.get(left.end_byte()..right.start_byte()) else {
            return false;
        };
        // Rust line comments can include the newline. A second one separates
        // the documentation from the declaration, even with CRLF line endings.
        let mut saw_newline = left.kind() == "line_comment"
            && left.end_position().column == 0
            && left.end_position().row > left.start_position().row;
        let mut bytes = gap.iter().copied().peekable();
        while let Some(byte) = bytes.next() {
            if byte == b'\r' || byte == b'\n' {
                if saw_newline {
                    return false;
                }
                saw_newline = true;
                if byte == b'\r' {
                    bytes.next_if_eq(&b'\n');
                }
            } else if !byte.is_ascii_whitespace() {
                return false;
            }
        }
        true
    }

    pub fn starts_uppercase(text: &str) -> bool {
        text.chars().next().is_some_and(char::is_uppercase)
    }

    pub fn line_of(node: &Node) -> u32 {
        (node.start_position().row + 1) as u32
    }
    /// Declaration text from the node start up to its body — the signature as
    /// written, minus the opening brace. Languages whose declarations can end
    /// in something other than a body (Rust `;`, C# `=>`) specialise this.
    pub fn signature_until_body(node: &Node, source: &[u8]) -> Option<String> {
        let body = node.child_by_field_name("body")?;
        let header_end = body.start_byte();
        let start = node.start_byte();
        if header_end <= start {
            return None;
        }
        let text = std::str::from_utf8(&source[start..header_end]).ok()?;
        let trimmed = text
            .trim_end_matches(|c: char| c == '{' || c.is_whitespace())
            .to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    #[cfg(test)]
    pub struct TestSource {
        path: std::path::PathBuf,
        _directory: tempfile::TempDir,
    }

    #[cfg(test)]
    impl std::ops::Deref for TestSource {
        type Target = std::path::Path;

        fn deref(&self) -> &Self::Target {
            &self.path
        }
    }

    #[cfg(test)]
    pub fn write_tmp(lang: &str, name: &str, content: &str) -> TestSource {
        let directory = tempfile::Builder::new().prefix(lang).tempdir().unwrap();
        let path = directory.path().join(name);
        std::fs::write(&path, content).unwrap();
        TestSource {
            path,
            _directory: directory,
        }
    }

    #[test]
    fn write_tmp_isolates_identical_names_and_cleans_up_on_return_and_unwind() {
        let directory = {
            let live = write_tmp("go", "main.go", "first");
            assert_eq!(live.file_name().unwrap(), "main.go");

            let panic = std::panic::catch_unwind(|| {
                let other = write_tmp("go", "main.go", "second");
                assert_eq!(std::fs::read_to_string(&*other).unwrap(), "second");
                std::panic::panic_any(other.parent().unwrap().to_path_buf());
            })
            .unwrap_err();
            let other_directory = panic
                .downcast::<std::path::PathBuf>()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
            assert!(!other_directory.try_exists().unwrap());
            assert_eq!(std::fs::read_to_string(&*live).unwrap(), "first");
            live.parent().unwrap().to_path_buf()
        };
        assert!(!directory.try_exists().unwrap());
    }
}

#[cfg(test)]
mod stale_path_tests {
    use super::*;
    use crate::git::tests::run as git;
    use std::fs;

    #[test]
    fn manual_index_selects_the_files_the_freshness_check_expects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("app.py"), "def app():\n    return 1\n").unwrap();
        // Git does not read `.ignore`, so the freshness inventory lists this file.
        fs::write(root.join("gen.py"), "def generated():\n    return 1\n").unwrap();
        fs::write(root.join(".ignore"), "gen.py\n").unwrap();
        let mut store = crate::store::Store::open(root.join("mmcg.db")).unwrap();

        Indexer::new(&root).index_all(&mut store, false).unwrap();

        assert!(store.file_mtime("gen.py").unwrap().is_some());
        let stale = stale_paths_controlled(
            &store,
            &root,
            10,
            AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap()
        .paths;
        assert!(stale.is_empty(), "{stale:?}");
    }

    #[test]
    fn manual_index_ignores_rules_git_does_not_apply_to_the_work_tree() {
        let directory = tempfile::tempdir().unwrap();
        let outer = directory.path().canonicalize().unwrap();
        // A parent `.gitignore` outside the work tree, as in a dotfiles home.
        fs::write(outer.join(".gitignore"), "p*.py\n").unwrap();
        let root = outer.join("project");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("pnew.py"), "def added():\n    return 1\n").unwrap();
        let mut store = crate::store::Store::open(outer.join("mmcg.db")).unwrap();

        Indexer::new(&root).index_all(&mut store, false).unwrap();

        assert!(store.file_mtime("pnew.py").unwrap().is_some());
        let stale = stale_paths_controlled(
            &store,
            &root,
            10,
            AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap()
        .paths;
        assert!(stale.is_empty(), "{stale:?}");
    }

    #[test]
    fn non_utf8_git_paths_are_skipped_unless_they_name_a_source_language() {
        assert!(unportable_non_source_git_path(b"docs/notes-\xff.txt"));
        assert!(unportable_non_source_git_path(b"assets/\xff"));
        assert!(!unportable_non_source_git_path(b"src/m\xff.py"));
    }

    #[test]
    fn index_outside_git_can_be_checked_for_freshness() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::write(root.join("app.py"), "def app():\n    return 1\n").unwrap();
        fs::write(root.join(".gitignore"), "skipped.py\n").unwrap();
        fs::write(root.join("skipped.py"), "def skipped():\n    return 1\n").unwrap();
        let mut store = crate::store::Store::open(root.join("mmcg.db")).unwrap();
        Indexer::new(&root).index_all(&mut store, false).unwrap();
        let check = |store: &crate::store::Store| {
            stale_paths_controlled(
                store,
                &root,
                10,
                AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
                AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
                crate::bounded_fs::ReadControl::default(),
            )
            .unwrap()
            .paths
        };

        assert!(check(&store).is_empty());
        fs::write(root.join("added.py"), "def added():\n    return 1\n").unwrap();
        assert_eq!(check(&store), vec!["added.py".to_string()]);
    }

    #[test]
    fn stale_paths_compare_each_file_to_its_stored_mtime() {
        let root = std::env::temp_dir().join(format!(
            "mmcg-status-wal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q"]);
        let db = root.join("mmcg.db");
        let source = root.join("src/lib.rs");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"fn current() {}\n").unwrap();
        let store = crate::store::Store::open(&db).unwrap();
        store.upsert_file("src/lib.rs", 10, 1).unwrap();
        drop(store);
        let newer = std::time::UNIX_EPOCH + std::time::Duration::from_secs(20);
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(newer)
            .unwrap();

        let snapshot = crate::store::Store::open_read_only(&db).unwrap();
        let stale = stale_paths_controlled(
            &snapshot,
            &root,
            10,
            crate::indexer::AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            crate::indexer::AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap()
        .paths;
        assert_eq!(stale, vec!["src/lib.rs".to_string()]);
        assert!(snapshot.source_snapshot_unchanged().unwrap());
        drop(snapshot);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn stale_paths_ignore_binary_source_with_nul_after_admission_prefix() {
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "-q"]);
        let source = root.path().join("late_nul.rs");
        let mut bytes = vec![b'a'; 9_000];
        bytes.push(0);
        fs::write(&source, bytes).unwrap();
        git(root.path(), &["add", "late_nul.rs"]);
        let db = root.path().join("mmcg.db");
        let mut store = crate::store::Store::open(&db).unwrap();
        let stats = crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, false)
            .unwrap();
        assert_eq!(stats.files_skipped_binary, 1);
        assert!(stale_paths_controlled(
            &store,
            root.path(),
            10,
            crate::indexer::AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            crate::indexer::AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap()
        .paths
        .is_empty());
        assert!(crate::lens::validate_index_snapshot(
            &store,
            &root.path().canonicalize().unwrap(),
            None,
        )
        .is_ok());
    }

    #[test]
    fn stale_paths_treat_a_stably_deleted_tracked_source_as_current_after_purge() {
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "-q"]);
        let source = root.path().join("src/lib.rs");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"fn removed() {}\n").unwrap();
        git(root.path(), &["add", "src/lib.rs"]);
        fs::remove_file(&source).unwrap();

        let db = root.path().join("mmcg.db");
        let store = crate::store::Store::open(&db).unwrap();
        let scan = || {
            stale_paths_controlled(
                &store,
                root.path(),
                10,
                crate::indexer::AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
                crate::indexer::AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
                crate::bounded_fs::ReadControl::default(),
            )
            .unwrap()
            .paths
        };
        assert!(scan().is_empty());
        store.upsert_file("src/lib.rs", 1, 1).unwrap();
        assert_eq!(scan(), vec!["src/lib.rs".to_string()]);
    }

    #[test]
    fn stale_paths_detect_an_older_source_mtime() {
        let root = std::env::temp_dir().join(format!(
            "mmcg-status-older-mtime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("src")).unwrap();
        git(&root, &["init", "-q"]);
        let db = root.join("mmcg.db");
        let source = root.join("src/lib.rs");
        fs::write(&source, b"fn restored() {}\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(5))
            .unwrap();
        let store = crate::store::Store::open(&db).unwrap();
        store.upsert_file("src/lib.rs", 10, 1).unwrap();
        drop(store);

        let snapshot = crate::store::Store::open_read_only(&db).unwrap();
        let stale = stale_paths_controlled(
            &snapshot,
            &root,
            10,
            crate::indexer::AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            crate::indexer::AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap()
        .paths;
        assert_eq!(stale, vec!["src/lib.rs".to_string()]);
        assert!(snapshot.source_snapshot_unchanged().unwrap());
        drop(snapshot);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn stale_paths_reads_current_file_rows_from_wal() {
        let root = std::env::temp_dir().join(format!(
            "mmcg-status-live-wal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("src/lib.rs");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(&source, b"fn current() {}\n").unwrap();
        let mtime = source
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let db = root.join("mmcg.db");
        let store = crate::store::Store::open(&db).unwrap();
        store.upsert_file("src/lib.rs", mtime, 1).unwrap();

        assert!(root.join("mmcg.db-wal").is_file());
        let snapshot = crate::store::Store::open_read_only(&db).unwrap();
        let stale = stale_paths_controlled(
            &snapshot,
            &root,
            10,
            crate::indexer::AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            crate::indexer::AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap()
        .paths;
        assert!(stale.is_empty());
        assert!(snapshot.source_snapshot_unchanged().unwrap());
        drop(snapshot);
        drop(store);
        fs::remove_dir_all(root).ok();
    }
}

#[cfg(test)]
mod index_outcome_tests {
    use super::*;
    use crate::store::Store;
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn write_at(path: &Path, content: impl AsRef<[u8]>, second: u64) {
        fs::write(path, content).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + second))
            .unwrap();
    }

    fn stale(store: &Store, root: &Path) -> StaleScan {
        stale_paths_controlled(
            store,
            root,
            10,
            AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            ReadControl::default(),
        )
        .unwrap()
    }

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        git(&root, &["init", "-q", "--initial-branch=main"]);
        (directory, root)
    }

    #[test]
    fn a_source_that_gains_a_late_nul_byte_leaves_the_index() {
        let (_directory, root) = repository();
        let mut body = "def old_name():\n    return 1\n".to_string();
        while body.len() < 12_000 {
            body.push_str("# padding keeps the NUL after the sniffed prefix\n");
        }
        write_at(&root.join("big.py"), &body, 0);
        write_at(&root.join("a.py"), "def alpha():\n    return 1\n", 0);
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let indexer = Indexer::new(&root);
        assert_eq!(
            indexer.index_all(&mut store, false).unwrap().files_indexed,
            2
        );

        body.push_str("x = '\0'\n");
        write_at(&root.join("big.py"), &body, 1);
        let stats = indexer.index_all(&mut store, false).unwrap();

        assert_eq!(stats.files_skipped_binary, 1);
        assert_eq!(store.indexed_paths().unwrap(), vec!["a.py"]);
        assert!(store
            .search_symbols("old_name", None, None)
            .unwrap()
            .is_empty());
        assert!(stale(&store, &root).paths.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_source_does_not_keep_the_contracts_dirty() {
        let (_directory, root) = repository();
        write_at(&root.join("real.py"), "def real():\n    return 1\n", 0);
        std::os::unix::fs::symlink("real.py", root.join("alias.py")).unwrap();
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let indexer = Indexer::new(&root);

        indexer.index_all(&mut store, false).unwrap();
        assert!(store.extractor_contract_current().unwrap());
        assert!(store.concept_contract_current().unwrap());

        let second = indexer.index_all(&mut store, false).unwrap();
        assert_eq!((second.files_indexed, second.files_unchanged), (0, 1));
        assert!(second.complete());
        let scan = stale(&store, &root);
        assert_eq!(scan.unindexable, vec!["alias.py"]);
        assert!(scan.paths.is_empty(), "{:?}", scan.paths);
    }

    #[cfg(unix)]
    #[test]
    fn a_source_replaced_by_a_symlink_is_stale_until_its_rows_are_purged() {
        let (_directory, root) = repository();
        write_at(&root.join("real.py"), "def real():\n    return 1\n", 0);
        write_at(&root.join("alias.py"), "def alias():\n    return 2\n", 0);
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let indexer = Indexer::new(&root);
        indexer.index_all(&mut store, false).unwrap();

        std::fs::remove_file(root.join("alias.py")).unwrap();
        std::os::unix::fs::symlink("real.py", root.join("alias.py")).unwrap();
        assert_eq!(stale(&store, &root).paths, vec!["alias.py"]);

        assert!(indexer.index_all(&mut store, false).unwrap().complete());
        let scan = stale(&store, &root);
        assert_eq!(scan.unindexable, vec!["alias.py"]);
        assert!(scan.paths.is_empty(), "{:?}", scan.paths);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_source_keeps_its_indexed_rows() {
        use std::os::unix::fs::PermissionsExt;
        let (_directory, root) = repository();
        write_at(&root.join("kept.py"), "def kept():\n    return 1\n", 0);
        write_at(&root.join("other.py"), "def other():\n    return 1\n", 0);
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let indexer = Indexer::new(&root);
        indexer.index_all(&mut store, false).unwrap();

        fs::set_permissions(root.join("kept.py"), fs::Permissions::from_mode(0o000)).unwrap();
        let stats = indexer.index_all(&mut store, false);
        fs::set_permissions(root.join("kept.py"), fs::Permissions::from_mode(0o644)).unwrap();
        let stats = stats.unwrap();

        assert_eq!(stats.files_failed, 1);
        let failed: Vec<&str> = stats
            .failed_sources
            .iter()
            .map(|s| s.path.as_str())
            .collect();
        assert_eq!(failed, vec!["kept.py"]);
        assert!(
            stats.failed_sources[0].reason.starts_with("io: "),
            "{:?}",
            stats.failed_sources
        );
        assert_eq!(store.indexed_paths().unwrap(), vec!["kept.py", "other.py"]);
        assert_eq!(store.search_symbols("kept", None, None).unwrap().len(), 1);
        assert_eq!(last_failed_sources(&store).unwrap(), stats.failed_sources);
        assert!(indexer.index_all(&mut store, false).unwrap().complete());
        assert!(last_failed_sources(&store).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_with_indexed_sources_outside_git_fails_the_index() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        write_at(&root.join("top.py"), "def top():\n    return 1\n", 0);
        fs::create_dir(root.join("sub")).unwrap();
        write_at(
            &root.join("sub/hidden.py"),
            "def hidden():\n    return 1\n",
            0,
        );
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let indexer = Indexer::new(&root);
        indexer.index_all(&mut store, false).unwrap();

        fs::set_permissions(root.join("sub"), fs::Permissions::from_mode(0o000)).unwrap();
        let indexed = indexer.index_all(&mut store, false);
        let scan = stale_paths_controlled(
            &store,
            &root,
            10,
            AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            ReadControl::default(),
        );
        fs::set_permissions(root.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();

        assert!(indexed.is_err(), "{indexed:?}");
        assert!(scan.is_err(), "{scan:?}");
        assert_eq!(
            store.indexed_paths().unwrap(),
            vec!["sub/hidden.py", "top.py"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_without_indexed_sources_outside_git_is_skipped() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        write_at(&root.join("top.py"), "def top():\n    return 1\n", 0);
        fs::create_dir(root.join("pgdata")).unwrap();
        fs::write(root.join("pgdata/PG_VERSION"), "16\n").unwrap();
        fs::set_permissions(root.join("pgdata"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(root.join("pgdata")).is_ok() {
            // Running as root bypasses directory permissions.
            fs::set_permissions(root.join("pgdata"), fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let indexed = Indexer::new(&root).index_all(&mut store, false);
        let scan = stale_paths_controlled(
            &store,
            &root,
            10,
            AUTO_REFRESH_SOURCE_CANDIDATE_LIMIT,
            AUTO_REFRESH_SOURCE_AGGREGATE_BYTES,
            ReadControl::default(),
        );
        fs::set_permissions(root.join("pgdata"), fs::Permissions::from_mode(0o755)).unwrap();

        assert!(indexed.unwrap().complete());
        assert_eq!(store.indexed_paths().unwrap(), vec!["top.py"]);
        assert!(scan.unwrap().paths.is_empty());
    }

    #[test]
    fn the_source_inventory_holds_only_source_paths() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        fs::write(root.join("one.py"), "def one(): pass\n").unwrap();
        fs::write(root.join("notes.txt"), "text\n").unwrap();
        fs::write(root.join("README.md"), "# readme\n").unwrap();
        for in_git in [false, true] {
            if in_git {
                git(&root, &["init", "-q", "--initial-branch=main"]);
            }
            let capability = RootCapability::open(&root).unwrap();
            let inventory =
                source_candidates_bounded(&capability, 10, ReadControl::default()).unwrap();
            assert_eq!(inventory.sources, vec![root.join("one.py")], "git={in_git}");
            assert_eq!(inventory.other_files.count, 2, "git={in_git}");
        }
    }

    #[test]
    fn a_submodule_is_reported_as_skipped_not_as_an_unsupported_path() {
        let (_directory, root) = repository();
        write_at(&root.join("top.py"), "def top():\n    return 1\n", 0);
        fs::write(
            root.join(".gitmodules"),
            "[submodule \"vendor_sub\"]\n\tpath = vendor_sub\n\turl = ./vendor_sub\n",
        )
        .unwrap();
        fs::create_dir(root.join("vendor_sub")).unwrap();
        git(
            &root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,5fbb99b72a6217282bab1e1f6f0a8f336c34bbe9,vendor_sub",
            ],
        );
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        let stats = Indexer::new(&root).index_all(&mut store, false).unwrap();
        assert!(
            !stats.skipped_paths.iter().any(|path| path == "vendor_sub"),
            "{:?}",
            stats.skipped_paths
        );
        assert_eq!(stats.files_skipped_submodule, 1);
        assert_eq!(stats.skipped_submodule_paths, vec!["vendor_sub"]);
        assert_eq!(stale(&store, &root).submodules, 1);
    }

    #[test]
    fn two_index_writers_never_interleave() {
        let (_directory, root) = repository();
        for index in 0..3 {
            write_at(
                &root.join(format!("m{index}.py")),
                format!("def f{index}():\n    return {index}\n"),
                0,
            );
        }
        let database = root.join(".mastermind/mmcg.db");
        let mut first = Store::open(&database).unwrap();
        type Outcome = std::sync::Arc<std::sync::Mutex<Option<Result<IndexStats, IndexError>>>>;
        let nested: Outcome = Default::default();
        let observed = std::sync::Arc::clone(&nested);
        let nested_root = root.clone();
        let nested_database = database.clone();
        let indexer = Indexer::new(&root).with_after_file_commit(move || {
            let mut slot = observed.lock().unwrap();
            if slot.is_some() {
                return;
            }
            let mut second = Store::open(&nested_database).unwrap();
            second.push_work_budget(crate::store::WorkBudget::from_millis(300));
            *slot = Some(Indexer::new(&nested_root).index_all(&mut second, true));
            second.pop_work_budget();
        });
        indexer.index_all(&mut first, false).unwrap();
        let nested = nested.lock().unwrap().take().unwrap();
        assert!(matches!(nested, Err(IndexError::Busy)), "{nested:?}");
    }
}
