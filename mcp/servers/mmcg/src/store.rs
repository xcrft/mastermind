//! SQLite storage for the code graph.
//!
//! Schema:
//!   symbols(id, name, kind, file_path, line_start, line_end, signature, parent_id)
//!   edges(id, from_id, to_id?, to_name, kind, line)
//!   files(path, indexed_at, symbol_count)
//!   semantic_* (optional compiler-resolved overlay; never rewrites the graph)
//!   fact_* (validated declarative evidence; never rewrites the graph)
//!   meta(key, value)

use crate::facts::{
    source_public_id, FactAnnotation, FactArtifact, FactFileRecord, FactImportBatch,
    FactQueryFilter, FactRelationship, FactSourceRecord,
};
use crate::scip_overlay::{SemanticDefinition, SemanticEdge, SemanticImportBatch, SemanticSource};
use rusqlite::{
    params, types::Value as SqlValue, Connection, OpenFlags, OptionalExtension, Result as SqlResult,
};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// SQL for the language family an import can resolve within. JavaScript,
/// TypeScript, TSX and Vue import each other, other languages only themselves.
macro_rules! import_family {
    ($column:literal) => {
        concat!(
            "(CASE WHEN ",
            $column,
            " IN ('javascript','typescript','tsx','vue') THEN 'js' ELSE ",
            $column,
            " END)"
        )
    };
}

const SCHEMA_VERSION: &str = "9";
/// Tables that query tools read without checking for them. Optional semantic
/// and fact tables are checked where they are used.
const TOOL_TABLES: [&str; 8] = [
    "symbols",
    "edges",
    "files",
    "meta",
    "project_history_fts",
    "document_section_fts",
    "project_evidence",
    "project_claim",
];
const PRODUCTION_CLASSIFICATION_META_KEY: &str = "production_classification_version";
const PRODUCTION_CLASSIFICATION_VERSION: &str = "production-paths-v2";
pub const CONCEPT_NORMALIZATION_META_KEY: &str = "concept_normalization_version";
pub const CONCEPT_NORMALIZATION_VERSION: &str = "mmcg-concepts-v5";
/// The concept key also holds the dirty marker, which loses the version that
/// wrote it. This key keeps the newest contract that finalized the index.
const CONCEPT_NORMALIZATION_NEWEST_META_KEY: &str = "concept_normalization_newest_version";
pub const CONCEPT_DOCUMENTATION_SUPPORTED_LANGUAGES: &str = "javascript,python,rust,tsx,typescript";
pub const CONCEPT_DOCUMENTATION_INDEXED_META_KEY: &str = "concept_documentation_indexed_count";
pub const CONCEPT_DOCUMENTATION_SECRET_OMITTED_META_KEY: &str =
    "concept_documentation_secret_omitted_count";
pub const CONCEPT_DOCUMENTATION_SIZE_OMITTED_META_KEY: &str =
    "concept_documentation_size_omitted_count";
pub const CONCEPT_DOCUMENTATION_UNSUPPORTED_META_KEY: &str =
    "concept_documentation_unsupported_language_count";
pub const CONCEPT_DOCUMENTATION_LANGUAGES_META_KEY: &str =
    "concept_documentation_supported_languages";
pub const CONCEPT_TERM_MAX_BYTES: usize = 64;
pub const CONCEPT_SIGNATURE_MAX_BYTES: usize = 256;
pub const CONCEPT_DOCUMENTATION_MAX_BYTES: usize = 512;
const CONCEPT_FIELD_MAX_BYTES: usize = CONCEPT_DOCUMENTATION_MAX_BYTES;
const CONCEPT_INDEX_TERM_LIMIT: usize = 128;
const CONCEPT_SIGNATURE_SCAN_MAX_BYTES: usize = 64 * 1024;
const CONCEPT_CONTRACT_DIRTY: &str = "dirty";
static INSERT_SYMBOL_SAVEPOINT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
const CONCEPT_SCHEMA_DROP_SQL: &str = r#"
    DROP TRIGGER IF EXISTS symbol_concepts_graph_ai;
    DROP TRIGGER IF EXISTS symbol_concepts_graph_ad;
    DROP TRIGGER IF EXISTS symbol_concepts_graph_au;
    DROP TRIGGER IF EXISTS symbol_concepts_ai;
    DROP TRIGGER IF EXISTS symbol_concepts_ad;
    DROP TRIGGER IF EXISTS symbol_concepts_au;
    DROP TABLE IF EXISTS symbol_concepts_fts;
    DROP TABLE IF EXISTS concept_documentation_file_stats;
    DROP TABLE IF EXISTS symbol_concepts;
"#;
const CONCEPT_SCHEMA_DDL: &str = r#"
    CREATE TABLE symbol_concepts (
        symbol_id             INTEGER PRIMARY KEY
                              REFERENCES symbols(id) ON DELETE CASCADE,
        name_search           TEXT NOT NULL,
        path_search           TEXT NOT NULL,
        path_sort             TEXT NOT NULL,
        signature_search      TEXT NOT NULL,
        documentation_search  TEXT NOT NULL DEFAULT ''
    );
    CREATE TABLE concept_documentation_file_stats (
        path                TEXT PRIMARY KEY
                            REFERENCES files(path) ON DELETE CASCADE,
        language_supported  INTEGER NOT NULL
                            CHECK(language_supported IN (0, 1)),
        indexed_documents   INTEGER NOT NULL CHECK(indexed_documents >= 0),
        secret_omitted      INTEGER NOT NULL CHECK(secret_omitted >= 0),
        size_omitted        INTEGER NOT NULL CHECK(size_omitted >= 0)
    );
    CREATE VIRTUAL TABLE symbol_concepts_fts USING fts5(
        name_search,
        path_search,
        signature_search,
        documentation_search,
        content='symbol_concepts',
        content_rowid='symbol_id',
        tokenize = "porter unicode61 remove_diacritics 0 tokenchars '_'"
    );
    CREATE TRIGGER symbol_concepts_ai
    AFTER INSERT ON symbol_concepts BEGIN
        INSERT INTO symbol_concepts_fts(
            rowid, name_search, path_search, signature_search,
            documentation_search
        ) VALUES (
            new.symbol_id, new.name_search, new.path_search,
            new.signature_search, new.documentation_search
        );
    END;
    CREATE TRIGGER symbol_concepts_ad
    AFTER DELETE ON symbol_concepts BEGIN
        INSERT INTO symbol_concepts_fts(
            symbol_concepts_fts, rowid, name_search, path_search,
            signature_search, documentation_search
        ) VALUES (
            'delete', old.symbol_id, old.name_search, old.path_search,
            old.signature_search, old.documentation_search
        );
    END;
    CREATE TRIGGER symbol_concepts_au
    AFTER UPDATE ON symbol_concepts BEGIN
        INSERT INTO symbol_concepts_fts(
            symbol_concepts_fts, rowid, name_search, path_search,
            signature_search, documentation_search
        ) VALUES (
            'delete', old.symbol_id, old.name_search, old.path_search,
            old.signature_search, old.documentation_search
        );
        INSERT INTO symbol_concepts_fts(
            rowid, name_search, path_search, signature_search,
            documentation_search
        ) VALUES (
            new.symbol_id, new.name_search, new.path_search,
            new.signature_search, new.documentation_search
        );
    END;
    CREATE TRIGGER symbol_concepts_graph_ai
    AFTER INSERT ON symbols BEGIN
        INSERT INTO meta(key, value)
        VALUES ('concept_normalization_version', 'dirty')
        ON CONFLICT(key) DO UPDATE SET value = excluded.value
        WHERE meta.value <> excluded.value;
    END;
    CREATE TRIGGER symbol_concepts_graph_ad
    AFTER DELETE ON symbols BEGIN
        INSERT INTO meta(key, value)
        VALUES ('concept_normalization_version', 'dirty')
        ON CONFLICT(key) DO UPDATE SET value = excluded.value
        WHERE meta.value <> excluded.value;
    END;
    CREATE TRIGGER symbol_concepts_graph_au
    AFTER UPDATE ON symbols BEGIN
        INSERT INTO meta(key, value)
        VALUES ('concept_normalization_version', 'dirty')
        ON CONFLICT(key) DO UPDATE SET value = excluded.value
        WHERE meta.value <> excluded.value;
    END;
"#;
const CONCEPT_SHADOW_REPAIR_SQL: &str = r#"
    CREATE TABLE IF NOT EXISTS 'symbol_concepts_fts_config'(k PRIMARY KEY, v) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS 'symbol_concepts_fts_data'(id INTEGER PRIMARY KEY, block BLOB);
    CREATE TABLE IF NOT EXISTS 'symbol_concepts_fts_docsize'(id INTEGER PRIMARY KEY, sz BLOB);
    CREATE TABLE IF NOT EXISTS 'symbol_concepts_fts_idx'(
        segid, term, pgno, PRIMARY KEY(segid, term)
    ) WITHOUT ROWID;
    INSERT OR IGNORE INTO symbol_concepts_fts_config(k, v) VALUES ('version', 4);
    INSERT OR IGNORE INTO symbol_concepts_fts_data(id, block) VALUES (1, x'');
    INSERT OR IGNORE INTO symbol_concepts_fts_data(id, block) VALUES (10, zeroblob(7));
"#;
const CONCEPT_SHADOW_NAMES: &[&str] = &[
    "symbol_concepts_fts_config",
    "symbol_concepts_fts_data",
    "symbol_concepts_fts_docsize",
    "symbol_concepts_fts_idx",
];
const CONCEPT_TRIGGER_NAMES: &[&str] = &[
    "symbol_concepts_graph_ai",
    "symbol_concepts_graph_ad",
    "symbol_concepts_graph_au",
    "symbol_concepts_ai",
    "symbol_concepts_ad",
    "symbol_concepts_au",
];
const CONCEPT_SCHEMA_OBJECTS: &[(&str, &str)] = &[
    ("table", "symbol_concepts"),
    ("table", "concept_documentation_file_stats"),
    ("table", "symbol_concepts_fts"),
    ("table", "symbol_concepts_fts_config"),
    ("table", "symbol_concepts_fts_data"),
    ("table", "symbol_concepts_fts_docsize"),
    ("table", "symbol_concepts_fts_idx"),
    ("trigger", "symbol_concepts_ai"),
    ("trigger", "symbol_concepts_ad"),
    ("trigger", "symbol_concepts_au"),
    ("trigger", "symbol_concepts_graph_ai"),
    ("trigger", "symbol_concepts_graph_ad"),
    ("trigger", "symbol_concepts_graph_au"),
];
static CONCEPT_SCHEMA_CONTRACT: OnceLock<Vec<(&'static str, &'static str, String)>> =
    OnceLock::new();
const READ_ONLY_SNAPSHOT_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const READ_ONLY_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);
/// Sibling of the database file. It persists: removing a lock file lets two
/// writers lock two different files.
pub(crate) const WRITER_LOCK_SUFFIX: &str = "-writer.lock";
/// The commit `HEAD` named while the last complete index ran.
pub const INDEXED_COMMIT_META_KEY: &str = "indexed_commit";
/// A JSON array of the indexable paths whose index rows can differ from that
/// commit: the ones that differed from it while the index ran, and every path
/// written later by anything other than a complete index.
pub const INDEXED_CHANGED_PATHS_META_KEY: &str = "indexed_changed_paths";
/// XOR of one SHA-256 per file row outside that list, over its path and
/// content digest. A binary that does not know these keys can still write
/// rows. When the rows outside the list no longer give this value, the
/// recorded commit says nothing about them and is not used.
pub const INDEXED_ROWS_FINGERPRINT_META_KEY: &str = "indexed_rows_fingerprint";
/// Past this many listed paths the commit is dropped, and `impact` falls back
/// to the full source scan.
pub const INDEXED_CHANGED_PATH_LIMIT: usize = 1_000;
const WRITER_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const WRITER_LOCK_POLL: Duration = Duration::from_millis(25);

/// The derived graph and auxiliary tables. Every object is created with
/// `IF NOT EXISTS`, which is also how a current schema is recognized.
const GRAPH_SCHEMA_DDL: &str = r#"
            CREATE TABLE IF NOT EXISTS symbols (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                name         TEXT NOT NULL,
                kind         TEXT NOT NULL,
                file_path    TEXT NOT NULL,
                line_start   INTEGER NOT NULL,
                line_end     INTEGER NOT NULL,
                signature    TEXT,
                parent_id    INTEGER REFERENCES symbols(id) ON DELETE CASCADE,
                language     TEXT,
                decorators   TEXT,
                production   INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS idx_symbols_name ON symbols(name);
            CREATE INDEX IF NOT EXISTS idx_symbols_file ON symbols(file_path);
            CREATE INDEX IF NOT EXISTS idx_symbols_parent ON symbols(parent_id);
            CREATE INDEX IF NOT EXISTS idx_symbols_language ON symbols(language);
            CREATE INDEX IF NOT EXISTS idx_symbols_production_file
                ON symbols(production, file_path);
            CREATE INDEX IF NOT EXISTS idx_symbols_production_name
                ON symbols(production, name);

            CREATE TABLE IF NOT EXISTS edges (
                id        INTEGER PRIMARY KEY AUTOINCREMENT,
                from_id   INTEGER NOT NULL REFERENCES symbols(id) ON DELETE CASCADE,
                to_id     INTEGER REFERENCES symbols(id) ON DELETE SET NULL,
                to_name   TEXT NOT NULL,
                to_path   TEXT,
                to_type   TEXT,
                target_kind TEXT,
                kind      TEXT NOT NULL,
                line      INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_edges_from ON edges(from_id);
            CREATE INDEX IF NOT EXISTS idx_edges_to ON edges(to_id);
            CREATE INDEX IF NOT EXISTS idx_edges_to_name ON edges(to_name);
            CREATE INDEX IF NOT EXISTS idx_edges_to_path ON edges(to_path);
            CREATE INDEX IF NOT EXISTS idx_edges_to_type ON edges(to_type);
            CREATE INDEX IF NOT EXISTS idx_edges_kind ON edges(kind);
            CREATE INDEX IF NOT EXISTS idx_edges_calls_to_name
                ON edges(to_name, from_id) WHERE kind = 'calls';
            CREATE INDEX IF NOT EXISTS idx_edges_calls_to_type
                ON edges(to_type, from_id)
                WHERE kind = 'calls' AND to_type IS NOT NULL AND to_type <> '';
            CREATE INDEX IF NOT EXISTS idx_edges_impact_to_name
                ON edges(to_name, from_id) WHERE kind IN ('calls', 'references');
            CREATE INDEX IF NOT EXISTS idx_edges_impact_to_type
                ON edges(to_type, from_id)
                WHERE kind IN ('calls', 'references') AND to_type IS NOT NULL AND to_type <> '';

            CREATE TABLE IF NOT EXISTS files (
                path                    TEXT PRIMARY KEY,
                indexed_at              INTEGER NOT NULL,
                symbol_count            INTEGER NOT NULL,
                structural_fingerprint  TEXT NOT NULL DEFAULT '',
                content_sha256          TEXT NOT NULL DEFAULT '',
                production              INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS idx_files_production_path
                ON files(production, path);

            CREATE TABLE IF NOT EXISTS meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            -- Rebuildable search view over durable project-history Markdown.
            -- `kind` is metadata for exact filtering, not tokenized evidence.
            CREATE VIRTUAL TABLE IF NOT EXISTS project_history_fts USING fts5(
                path UNINDEXED,
                kind UNINDEXED,
                title,
                body,
                tokenize = 'porter unicode61 remove_diacritics 2'
            );
            CREATE VIRTUAL TABLE IF NOT EXISTS document_section_fts USING fts5(
                path UNINDEXED,
                kind UNINDEXED,
                section_id UNINDEXED,
                heading,
                start_line UNINDEXED,
                end_line UNINDEXED,
                body,
                tokenize = 'porter unicode61 remove_diacritics 2'
            );
            -- Rebuildable candidate decisions from explicit CONTEXT.md fields.
            -- Source-declared status never grants review authority.
            CREATE TABLE IF NOT EXISTS project_evidence (
                id                  TEXT PRIMARY KEY,
                section_id          TEXT NOT NULL,
                source_path         TEXT NOT NULL CHECK (source_path = 'CONTEXT.md'),
                source_line         INTEGER NOT NULL CHECK (source_line > 0),
                record_digest       TEXT NOT NULL,
                source_file_digest  TEXT NOT NULL,
                extractor_version   TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS project_evidence_line
                ON project_evidence(source_path, source_line);
            CREATE TABLE IF NOT EXISTS project_claim (
                id             TEXT PRIMARY KEY,
                kind           TEXT NOT NULL CHECK (kind = 'decision'),
                statement      TEXT NOT NULL,
                status         TEXT NOT NULL CHECK (status = 'candidate'),
                source_status  TEXT NOT NULL,
                review_status  TEXT NOT NULL CHECK (review_status = 'unknown'),
                evidence_id    TEXT NOT NULL UNIQUE REFERENCES project_evidence(id)
            );

            -- Optional SCIP semantic overlay. These tables are additive and
            -- deliberately separate from `symbols` / `edges`: Tree-sitter is
            -- still the default graph and remains usable when no overlay exists.
            CREATE TABLE IF NOT EXISTS semantic_sources (
                id                       INTEGER PRIMARY KEY CHECK (id = 1),
                tool_name                TEXT NOT NULL,
                tool_version             TEXT NOT NULL,
                project_root             TEXT NOT NULL,
                artifact_path            TEXT NOT NULL,
                artifact_sha256          TEXT NOT NULL,
                imported_at              INTEGER NOT NULL,
                document_count           INTEGER NOT NULL,
                definition_count         INTEGER NOT NULL,
                edge_count               INTEGER NOT NULL,
                text_verified_documents  INTEGER NOT NULL,
                repository_verified      INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS semantic_documents (
                path                  TEXT PRIMARY KEY,
                source_id             INTEGER NOT NULL REFERENCES semantic_sources(id) ON DELETE CASCADE,
                language              TEXT NOT NULL,
                position_encoding     TEXT NOT NULL,
                content_sha256        TEXT NOT NULL,
                source_text_verified  INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_semantic_documents_source
                ON semantic_documents(source_id);
            CREATE TABLE IF NOT EXISTS semantic_definitions (
                id             INTEGER PRIMARY KEY AUTOINCREMENT,
                source_id      INTEGER NOT NULL REFERENCES semantic_sources(id) ON DELETE CASCADE,
                symbol         TEXT NOT NULL,
                display_name   TEXT NOT NULL,
                kind           TEXT NOT NULL,
                file_path      TEXT NOT NULL REFERENCES semantic_documents(path) ON DELETE CASCADE,
                line           INTEGER NOT NULL,
                character      INTEGER NOT NULL,
                end_line       INTEGER NOT NULL,
                end_character  INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_semantic_definitions_symbol
                ON semantic_definitions(symbol);
            CREATE INDEX IF NOT EXISTS idx_semantic_definitions_display
                ON semantic_definitions(display_name);
            CREATE INDEX IF NOT EXISTS idx_semantic_definitions_file
                ON semantic_definitions(file_path);
            CREATE TABLE IF NOT EXISTS semantic_edges (
                id                 INTEGER PRIMARY KEY AUTOINCREMENT,
                source_id          INTEGER NOT NULL REFERENCES semantic_sources(id) ON DELETE CASCADE,
                from_symbol        TEXT,
                from_display_name  TEXT,
                from_file          TEXT NOT NULL REFERENCES semantic_documents(path) ON DELETE CASCADE,
                from_line          INTEGER NOT NULL,
                from_character     INTEGER NOT NULL,
                occurrence_line    INTEGER NOT NULL,
                occurrence_character INTEGER NOT NULL,
                to_symbol          TEXT NOT NULL,
                to_display_name    TEXT NOT NULL,
                to_file            TEXT REFERENCES semantic_documents(path) ON DELETE CASCADE,
                to_line            INTEGER,
                to_character       INTEGER,
                kind               TEXT NOT NULL,
                UNIQUE (
                    source_id, from_symbol, from_file, from_line, from_character,
                    occurrence_line, occurrence_character, to_symbol, to_file, kind
                )
            );
            CREATE INDEX IF NOT EXISTS idx_semantic_edges_from_symbol
                ON semantic_edges(from_symbol);
            CREATE INDEX IF NOT EXISTS idx_semantic_edges_to_symbol
                ON semantic_edges(to_symbol);
            CREATE INDEX IF NOT EXISTS idx_semantic_edges_from_file
                ON semantic_edges(from_file);
            CREATE INDEX IF NOT EXISTS idx_semantic_edges_to_file
                ON semantic_edges(to_file);
            CREATE INDEX IF NOT EXISTS idx_semantic_edges_kind
                ON semantic_edges(kind);

            -- Declarative community facts. Producers never receive SQLite
            -- access: Mastermind validates a v1 manifest, normalizes every
            -- record, and atomically owns these tables.
            CREATE TABLE IF NOT EXISTS fact_sources (
                id                   INTEGER PRIMARY KEY AUTOINCREMENT,
                api_version          TEXT NOT NULL,
                producer_name        TEXT NOT NULL,
                producer_version     TEXT NOT NULL,
                dataset              TEXT NOT NULL,
                provenance_kind      TEXT NOT NULL,
                capabilities         TEXT NOT NULL,
                repository_identity  TEXT NOT NULL,
                revision             TEXT NOT NULL,
                manifest_sha256      TEXT NOT NULL,
                manifest_bytes       INTEGER NOT NULL,
                signature_status     TEXT NOT NULL DEFAULT 'unsigned',
                signing_key_id       TEXT,
                signature_sha256     TEXT,
                signature_bytes      INTEGER,
                signing_public_key   TEXT,
                signature_value      TEXT,
                signed_manifest_digest TEXT,
                imported_at          INTEGER NOT NULL,
                file_count           INTEGER NOT NULL,
                annotation_count     INTEGER NOT NULL,
                relationship_count   INTEGER NOT NULL,
                UNIQUE (producer_name, dataset)
            );
            CREATE INDEX IF NOT EXISTS idx_fact_sources_revision
                ON fact_sources(repository_identity, revision);
            CREATE TABLE IF NOT EXISTS fact_files (
                source_id  INTEGER NOT NULL REFERENCES fact_sources(id) ON DELETE CASCADE,
                path       TEXT NOT NULL,
                sha256     TEXT NOT NULL,
                bytes      INTEGER NOT NULL,
                PRIMARY KEY (source_id, path)
            );
            CREATE INDEX IF NOT EXISTS idx_fact_files_path ON fact_files(path);
            CREATE TABLE IF NOT EXISTS fact_artifacts (
                source_id    INTEGER NOT NULL REFERENCES fact_sources(id) ON DELETE CASCADE,
                artifact_id  TEXT NOT NULL,
                path         TEXT NOT NULL,
                sha256       TEXT NOT NULL,
                bytes        INTEGER NOT NULL,
                PRIMARY KEY (source_id, artifact_id)
            );
            CREATE TABLE IF NOT EXISTS fact_annotations (
                source_id   INTEGER NOT NULL REFERENCES fact_sources(id) ON DELETE CASCADE,
                fact_id     TEXT NOT NULL,
                path        TEXT NOT NULL,
                line        INTEGER NOT NULL,
                column_no   INTEGER,
                end_line    INTEGER,
                end_column  INTEGER,
                severity    TEXT NOT NULL,
                category    TEXT NOT NULL,
                title       TEXT NOT NULL,
                message     TEXT NOT NULL,
                PRIMARY KEY (source_id, fact_id),
                FOREIGN KEY (source_id, path)
                    REFERENCES fact_files(source_id, path) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_fact_annotations_path
                ON fact_annotations(path, line);
            CREATE TABLE IF NOT EXISTS fact_relationships (
                source_id    INTEGER NOT NULL REFERENCES fact_sources(id) ON DELETE CASCADE,
                fact_id      TEXT NOT NULL,
                relation     TEXT NOT NULL,
                from_path    TEXT NOT NULL,
                from_line    INTEGER NOT NULL,
                from_column  INTEGER,
                to_path      TEXT NOT NULL,
                to_line      INTEGER NOT NULL,
                to_column    INTEGER,
                confidence   TEXT NOT NULL,
                label        TEXT NOT NULL,
                PRIMARY KEY (source_id, fact_id),
                FOREIGN KEY (source_id, from_path)
                    REFERENCES fact_files(source_id, path) ON DELETE CASCADE,
                FOREIGN KEY (source_id, to_path)
                    REFERENCES fact_files(source_id, path) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS idx_fact_relationships_from
                ON fact_relationships(from_path, from_line);
            CREATE INDEX IF NOT EXISTS idx_fact_relationships_to
                ON fact_relationships(to_path, to_line);
            "#;

/// Columns added after their table first shipped: (table, column, definition).
const ADDED_COLUMNS: [(&str, &str, &str); 10] = [
    (
        "files",
        "structural_fingerprint",
        "TEXT NOT NULL DEFAULT ''",
    ),
    ("files", "content_sha256", "TEXT NOT NULL DEFAULT ''"),
    (
        "semantic_sources",
        "repository_verified",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "fact_sources",
        "signature_status",
        "TEXT NOT NULL DEFAULT 'unsigned'",
    ),
    ("fact_sources", "signing_key_id", "TEXT"),
    ("fact_sources", "signature_sha256", "TEXT"),
    ("fact_sources", "signature_bytes", "INTEGER"),
    ("fact_sources", "signing_public_key", "TEXT"),
    ("fact_sources", "signature_value", "TEXT"),
    ("fact_sources", "signed_manifest_digest", "TEXT"),
];

fn graph_schema_object_names() -> Vec<&'static str> {
    GRAPH_SCHEMA_DDL
        .lines()
        .filter_map(|line| line.split("--").next()?.split_once("IF NOT EXISTS"))
        .filter_map(|(_, rest)| rest.split_whitespace().next())
        .map(|name| name.trim_end_matches('('))
        .collect()
}

fn stored_schema_version(connection: &Connection) -> SqlResult<Option<String>> {
    stored_meta_value(connection, "schema_version")
}

fn stored_meta_value(connection: &Connection, key: &str) -> SqlResult<Option<String>> {
    let meta_exists: bool = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !meta_exists {
        return Ok(None);
    }
    connection
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
}

/// Contract labels end in `-v<N>`. Any other stored value, such as the dirty
/// marker, is not newer.
fn contract_number(label: &str, current: &str) -> Option<u64> {
    let (family, _) = current.rsplit_once("-v")?;
    label.strip_prefix(family)?.strip_prefix("-v")?.parse().ok()
}

const NEWER_INDEX_GUIDANCE: &str = "use a newer mmcg binary";

fn newer_index_error(what: &str, stored: &str, current: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some(format!(
            "the index has {what} {stored}, newer than {what} {current} that this mmcg supports; {NEWER_INDEX_GUIDANCE}"
        )),
    )
}

/// The open failed because a newer binary wrote the index.
pub fn is_newer_index_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message)) if message.ends_with(NEWER_INDEX_GUIDANCE)
    )
}

/// A newer binary wrote this index. Rebuilding or migrating it here would
/// downgrade data that binary still reads, so every open fails instead.
fn refuse_newer_index(connection: &Connection) -> SqlResult<()> {
    let current: u64 = SCHEMA_VERSION.parse().expect("numeric schema version");
    if let Some(stored) = stored_schema_version(connection)? {
        if stored.parse::<u64>().is_ok_and(|stored| stored > current) {
            return Err(newer_index_error("schema version", &stored, SCHEMA_VERSION));
        }
    }
    for (what, keys, current) in [
        (
            "extractor contract",
            &[crate::indexer::EXTRACTOR_CONTRACT_META_KEY][..],
            crate::indexer::EXTRACTOR_CONTRACT_VERSION,
        ),
        (
            "concept contract",
            &[
                CONCEPT_NORMALIZATION_META_KEY,
                CONCEPT_NORMALIZATION_NEWEST_META_KEY,
            ][..],
            CONCEPT_NORMALIZATION_VERSION,
        ),
    ] {
        let current_number = contract_number(current, current).expect("numbered contract");
        for key in keys {
            let stored = stored_meta_value(connection, key)?.unwrap_or_default();
            if contract_number(&stored, current).is_some_and(|stored| stored > current_number) {
                return Err(newer_index_error(what, &stored, current));
            }
        }
    }
    Ok(())
}

fn column_exists(connection: &Connection, table: &str, column: &str) -> SqlResult<bool> {
    connection
        .query_row(
            "SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2",
            [table, column],
            |_| Ok(true),
        )
        .optional()
        .map(|found| found.unwrap_or(false))
}

/// Read-only opens never migrate, so a table that exists without a column
/// added later is not current.
fn added_columns_present(connection: &Connection) -> SqlResult<bool> {
    for (table, column, _) in ADDED_COLUMNS {
        let table_exists = connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |_| Ok(true),
            )
            .optional()?
            .is_some();
        if table_exists && !column_exists(connection, table, column)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> SqlResult<u64> {
    let value = row.get::<_, i64>(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

/// A per-request work-budget: a wall-clock deadline and/or a cap on SQLite
/// progress-handler ticks (each tick fires every 1,000 VM instructions).
/// `None` in either field means that dimension is unbounded. Read via
/// [`query_budget_ms_from_env`] for the env-var-driven defaults; construct
/// directly for tests that need an exact, deterministic budget.
#[derive(Debug, Clone, Copy, Default)]
pub struct WorkBudget {
    pub deadline: Option<Duration>,
    pub op_ticks: Option<u64>,
}

impl WorkBudget {
    pub const UNLIMITED: Self = Self {
        deadline: None,
        op_ticks: None,
    };

    /// `0` means unlimited (matches the `MMCG_QUERY_BUDGET_MS` / CLI contract:
    /// "0 = unlimited"). Any other value is a wall-clock deadline only.
    pub fn from_millis(budget_ms: u64) -> Self {
        if budget_ms == 0 {
            Self::UNLIMITED
        } else {
            Self {
                deadline: Some(Duration::from_millis(budget_ms)),
                op_ticks: None,
            }
        }
    }
}

fn impact_precision_budget() -> WorkBudget {
    #[cfg(test)]
    if let Some(budget) = IMPACT_PRECISION_BUDGET_OVERRIDE.with(Cell::get) {
        return budget;
    }
    WorkBudget {
        deadline: Some(Duration::from_secs(2)),
        op_ticks: Some(250_000),
    }
}

#[cfg(test)]
thread_local! {
    static IMPACT_PRECISION_BUDGET_OVERRIDE: Cell<Option<WorkBudget>> = const { Cell::new(None) };
    static FAIL_CONCEPT_SCHEMA_AFTER_SHADOW_REPAIR: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct ImpactPrecisionBudgetOverride {
    previous: Option<WorkBudget>,
}

#[cfg(test)]
impl Drop for ImpactPrecisionBudgetOverride {
    fn drop(&mut self) {
        IMPACT_PRECISION_BUDGET_OVERRIDE.with(|slot| slot.set(self.previous));
    }
}

#[cfg(test)]
pub(crate) fn override_impact_precision_budget(
    budget: WorkBudget,
) -> ImpactPrecisionBudgetOverride {
    let previous = IMPACT_PRECISION_BUDGET_OVERRIDE.with(|slot| slot.replace(Some(budget)));
    ImpactPrecisionBudgetOverride { previous }
}

/// Which mechanism raised a `SQLITE_INTERRUPT`-shaped error on the connection:
/// the work-budget guard itself, or an out-of-band client cancel notification
/// (`Connection::get_interrupt_handle().interrupt()`). Recorded on [`Store`]
/// immediately before each mechanism fires so callers can map budget expiry to
/// `work_limit_exceeded` and client cancel to `cancelled` without conflating
/// the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptSource {
    Budget,
    Cancel,
}

const INTERRUPT_NONE: u8 = 0;
const INTERRUPT_BUDGET: u8 = 1;
const INTERRUPT_CANCEL: u8 = 2;

/// One frame of the work-budget guard stack. Holds the *effective* (already
/// min-composed with the parent, if any) absolute deadline and op-tick cap, so
/// checking a frame never needs to re-walk its ancestors.
#[derive(Debug, Clone, Copy)]
struct GuardFrame {
    deadline: Option<Instant>,
    op_cap: Option<u64>,
    /// Snapshot of the shared ops counter when this frame was pushed — lets us
    /// compute "ticks consumed since this frame started" without a per-frame
    /// counter, so ticks consumed by a nested child frame still count against
    /// this frame's cap once the child pops back.
    ops_baseline: u64,
}

impl GuardFrame {
    fn expired(&self, ops_counter: &AtomicU64) -> bool {
        if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                return true;
            }
        }
        if let Some(cap) = self.op_cap {
            let used = ops_counter
                .load(Ordering::Relaxed)
                .saturating_sub(self.ops_baseline);
            if used >= cap {
                return true;
            }
        }
        false
    }
}

/// Read a millisecond budget from `MMCG_QUERY_BUDGET_MS`, falling back to
/// `default_ms` when unset, empty, or unparsable. `default_ms` differs by
/// context (MCP serve vs one-shot CLI queries) even though the env var is
/// shared.
pub fn query_budget_ms_from_env(default_ms: u64) -> u64 {
    std::env::var("MMCG_QUERY_BUDGET_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default_ms)
}

/// A cloneable, `Send + Sync` handle that lets another thread (the `serve_io`
/// reader thread) abort whatever query is currently running on this `Store`'s
/// connection — the cross-thread mechanism; the in-thread progress handler
/// cannot be fired externally. Records the interrupt source as `Cancel`
/// *before* calling into SQLite, so the source is never ambiguous with a
/// budget expiry.
#[derive(Clone)]
pub struct CancelHandle {
    interrupt_source: Arc<AtomicU8>,
    sqlite: Arc<rusqlite::InterruptHandle>,
}

impl CancelHandle {
    pub fn cancel(&self) {
        self.interrupt_source
            .store(INTERRUPT_CANCEL, Ordering::SeqCst);
        self.sqlite.interrupt();
    }
}

/// Default MCP-serve budget when `MMCG_QUERY_BUDGET_MS` is unset.
pub const DEFAULT_SERVE_BUDGET_MS: u64 = 10_000;
/// Default one-shot CLI-query budget when `MMCG_QUERY_BUDGET_MS` is unset.
pub const DEFAULT_CLI_BUDGET_MS: u64 = 60_000;

/// Work cap for `Store::dependency_cycles`: the largest number of distinct
/// file-pair import edges it will feed to Tarjan. Above this, the result is
/// reported as truncated ("incomplete and possibly inaccurate") without
/// computing SCCs at all.
pub const DEPENDENCY_CYCLE_PAIR_LIMIT: usize = 50_000;
pub(crate) const HEURISTIC_SYMBOL_LIMIT: usize = 50_000;

const DEPENDENCY_CYCLE_FILE_LIMIT: usize = DEPENDENCY_CYCLE_PAIR_LIMIT + 1;
const DEPENDENCY_CYCLE_PATH_BYTES: usize = 8 * 1024 * 1024;

type CppReverseLookup = BTreeMap<Rc<str>, Vec<(Rc<str>, Rc<str>)>>;

#[derive(Default)]
struct CycleSearch {
    paths: BTreeSet<Rc<str>>,
    path_bytes: usize,
    cache_paths: BTreeSet<Rc<str>>,
    cache_bytes: usize,
    cache_disabled: bool,
    work: usize,
    incomplete: bool,
    cpp_reverse: Option<CppReverseLookup>,
}

impl CycleSearch {
    fn step(&mut self) -> bool {
        if self.work == DEPENDENCY_CYCLE_PAIR_LIMIT {
            self.incomplete = true;
            return false;
        }
        self.work += 1;
        true
    }

    fn has_capacity(&self, path: &str) -> bool {
        self.paths.len() + self.cache_paths.len() < DEPENDENCY_CYCLE_FILE_LIMIT
            && path.len() <= DEPENDENCY_CYCLE_PATH_BYTES - self.path_bytes - self.cache_bytes
    }

    fn discard_cache(&mut self) {
        self.cpp_reverse = None;
        self.cache_paths.clear();
        self.cache_bytes = 0;
    }

    fn retain(&mut self, path: &str) -> Option<Rc<str>> {
        if let Some(path) = self.paths.get(path) {
            return Some(path.clone());
        }
        if let Some(path) = self.cache_paths.take(path) {
            self.cache_bytes -= path.len();
            self.path_bytes += path.len();
            self.paths.insert(path.clone());
            return Some(path);
        }
        if !self.has_capacity(path) {
            self.discard_cache();
            self.cache_disabled = true;
        }
        if !self.has_capacity(path) {
            self.incomplete = true;
            return None;
        }
        let path = Rc::<str>::from(path);
        self.path_bytes += path.len();
        self.paths.insert(path.clone());
        Some(path)
    }

    fn cache_retain(&mut self, path: &str) -> Option<Rc<str>> {
        if self.cache_disabled {
            return None;
        }
        if let Some(path) = self.paths.get(path).or_else(|| self.cache_paths.get(path)) {
            return Some(path.clone());
        }
        if !self.has_capacity(path) {
            self.discard_cache();
            self.cache_disabled = true;
            return None;
        }
        let path = Rc::<str>::from(path);
        self.cache_bytes += path.len();
        self.cache_paths.insert(path.clone());
        Some(path)
    }

    fn visit(&mut self, path: &str, visit: &mut impl FnMut(Rc<str>) -> bool) -> bool {
        if !self.step() {
            return true;
        }
        match self.retain(path) {
            Some(path) => visit(path),
            None => true,
        }
    }
}

fn row_text<'a>(row: &'a rusqlite::Row<'_>, index: usize) -> SqlResult<&'a str> {
    row.get_ref(index)?.as_str().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn cpp_include_exact_candidates(source: &str, include: &str) -> [Option<String>; 2] {
    [
        normalize_repo_relative(include),
        source
            .rsplit_once('/')
            .and_then(|(parent, _)| normalize_repo_relative(&format!("{parent}/{include}"))),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Symbol {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub file_path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub signature: Option<String>,
    pub parent_id: Option<i64>,
    /// Comma-bookended decorators/attributes/modifiers (e.g. `",Fact,"`,
    /// `",partial,sealed,"`); `None` if none. Used by `mmcg_unreferenced`
    /// filtering and `mmcg_search` partial-class collapse.
    pub decorators: Option<String>,
}

/// A bounded review inventory includes excluded children so their source cannot
/// leak into an eligible parent's operation text.
pub(crate) struct ConceptReviewSymbol {
    pub symbol: Symbol,
    pub language: String,
    pub name_search: String,
    pub path_search: String,
    pub signature_search: String,
    pub documentation_search: String,
    pub eligible: bool,
}

#[derive(Debug, Clone)]
pub struct MapBoundaryRow {
    pub component: String,
    pub symbol: Symbol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapBoundaryMatch {
    Direct,
    Recursive,
}

#[derive(Debug, Clone)]
pub struct MapBoundaryScope {
    pub label: String,
    pub path: String,
    pub match_mode: MapBoundaryMatch,
}

#[derive(Debug, Clone)]
pub struct MapCentralityRow {
    pub symbol: Symbol,
    pub in_degree: u32,
    pub name_collision: u32,
}

#[derive(Debug, Clone)]
pub struct SeedImpact {
    pub seed: String,
    pub symbol: Symbol,
    pub depth: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ImpactTarget<'a> {
    pub name: &'a str,
    pub definition: Option<(&'a str, u32, &'a str)>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RustCrateBinding {
    pub consumer: String,
    pub name: String,
    pub root: Option<String>,
}

pub(crate) struct ImpactHit {
    pub seed_indices: Rc<[usize]>,
    pub symbol: Symbol,
    pub depth: u32,
}

/// Column list for every SELECT that hydrates a [`Symbol`] via [`Store::row_to_symbol`].
/// Adding a column? Update both constants AND `row_to_symbol`.
const SYMBOL_COLS: &str =
    "id, name, kind, file_path, line_start, line_end, signature, parent_id, decorators";
const SYMBOL_COLS_S: &str = "s.id, s.name, s.kind, s.file_path, s.line_start, s.line_end, s.signature, s.parent_id, s.decorators";

/// One file and how many incoming edges resolve into it. See
/// [`Store::file_in_degrees`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileInDegree {
    pub file: String,
    pub in_degree: u32,
}

/// One file and its size (last symbol's end line — a proxy for line count).
/// See [`Store::largest_files`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct FileSize {
    pub file: String,
    pub lines: u32,
}

pub(crate) fn is_production_path(path: &str) -> bool {
    const SEGMENTS: &[&str] = &[
        "test",
        "tests",
        "__tests__",
        "fixture",
        "fixtures",
        "example",
        "examples",
        "demo",
        "demos",
        "benchmark",
        "benchmarks",
        "bench",
        "benches",
        "eval",
        "evals",
        "generated",
        "vendor",
        "node_modules",
        "target",
    ];
    let wrapped = format!("/{}/", path.to_ascii_lowercase());
    if SEGMENTS
        .iter()
        .any(|segment| wrapped.contains(&format!("/{segment}/")))
    {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    !(lower.starts_with("test_")
        || lower.contains("_test.")
        || lower.contains("_tests.")
        || lower.contains(".test.")
        || lower.contains(".tests.")
        || lower.contains(".spec.")
        || name
            .rsplit_once('.')
            .is_some_and(|(stem, _)| stem.ends_with("Test") || stem.ends_with("Tests")))
}

// Shared by incoming-reference queries and bounded map aggregation. Constraints
// rule out incompatible syntax; they do not resolve a receiver's runtime type.
const EDGE_NAME_MATCH_SQL: &str = "e.target_kind IS NULL
         OR (e.target_kind = 'function' AND target.kind IN ('function', 'struct', 'enum'))
         OR (e.target_kind = 'method' AND target.kind = 'method')
         OR (e.target_kind = 'scoped' AND target.kind IN ('function', 'method'))
         OR (e.target_kind = 'macro' AND target.kind = 'macro')";

const EDGE_TYPE_MATCH_SQL: &str = "e.target_kind IS NULL OR target.kind IN
    ('struct', 'enum', 'trait', 'impl', 'type', 'type_alias', 'mod')";

const RUST_IMPACT_BINDINGS_SQL: &str = "
    rust_local_crates AS MATERIALIZED (
        SELECT * FROM rust_crates WHERE root IS NOT NULL
    ),
    rust_foreign_crates AS MATERIALIZED (
        SELECT NULL AS consumer, 'std' AS name
        UNION ALL
        SELECT consumer, name FROM rust_crates WHERE root IS NULL AND name IS NOT NULL
    ),
    rust_items AS NOT MATERIALIZED (
        SELECT f.id, f.name, f.kind, f.parent_id,
               substr(f.file_path, 1, instr('/' || f.file_path, '/src/') + 3) AS root,
               substr(f.file_path, instr('/' || f.file_path, '/src/') + 4) AS relative,
               (WITH RECURSIVE owners(id, path) AS (
                   SELECT f.parent_id, ''
                   UNION ALL
                   SELECT m.parent_id, m.name || '::' || owners.path
                   FROM owners JOIN symbols m ON m.id = owners.id
                   WHERE m.kind = 'mod' LIMIT 32
               )
               SELECT owners.path FROM owners JOIN symbols m ON m.id = owners.id
               WHERE m.kind = 'module') AS modules
        FROM symbols f INDEXED BY idx_symbols_name
        WHERE f.language = 'rust' AND f.kind IN ('function', 'impl', 'mod')
          AND instr('/' || f.file_path, '/src/') > 0
    ),
    rust_item_paths AS NOT MATERIALIZED (
        SELECT id, name, kind, parent_id, modules, root, relative,
            'crate::' || CASE
                WHEN relative IN ('lib.rs', 'main.rs') THEN ''
                WHEN substr(relative, -7) = '/mod.rs' THEN replace(substr(relative, 1, length(relative)-7), '/', '::') || '::'
                ELSE replace(substr(relative, 1, length(relative)-3), '/', '::') || '::' END
            || modules || name AS path
        FROM rust_items
    ),
    rust_paths AS NOT MATERIALIZED (
        SELECT * FROM rust_item_paths WHERE kind = 'function'
    ),
    rust_modules AS MATERIALIZED (
        SELECT id, parent_id, substr(path, 1, length(path)-length(name)-2) AS parent_path,
               root || replace(substr(path, 8), '::', '/') AS stem
        FROM rust_item_paths WHERE kind = 'mod' AND modules IS NOT NULL
    ),
    rust_parents AS MATERIALIZED (
        SELECT id, parent_id, parent_path FROM rust_modules
        UNION ALL
        SELECT file.id, min(m.parent_id), min(m.parent_path)
        FROM rust_modules m CROSS JOIN symbols file INDEXED BY idx_symbols_file
          ON file.file_path IN (m.stem || '.rs', m.stem || '/mod.rs')
        WHERE file.kind = 'module'
        GROUP BY file.id HAVING count(*) = 1
    ),
    rust_external_paths AS NOT MATERIALIZED (
        SELECT r.id, r.name, c.consumer, c.name AS crate_name, c.name || substr(r.path, 6) AS path
        FROM rust_local_crates c CROSS JOIN rust_paths r ON r.root = c.root
        WHERE r.relative = 'lib.rs' OR (r.relative != 'main.rs' AND EXISTS (
            SELECT 1 FROM symbols m JOIN symbols parent ON parent.id = m.parent_id
            WHERE m.file_path = r.root || 'lib.rs' AND m.kind = 'mod' AND parent.kind = 'module'
              AND (r.relative = m.name || '.rs'
                   OR substr(r.relative, 1, length(m.name)+1) = m.name || '/')
        ))
    ),
    rust_locals AS NOT MATERIALIZED (
        SELECT f.id, f.name, f.file_path,
            CASE WHEN f.kind = 'method' THEN p.parent_id ELSE p.id END AS scope_id,
            CASE WHEN f.kind = 'method' THEN p.name ELSE f.name END AS binding,
            CASE WHEN f.kind = 'method' THEN p.name || '::' || f.name ELSE f.name END AS path
        FROM symbols f INDEXED BY idx_symbols_name
        JOIN symbols p ON p.id = f.parent_id
        WHERE f.kind = 'function' OR (f.kind = 'method' AND p.kind = 'impl')
    ),
    rust_inherent AS MATERIALIZED (
        SELECT m.id, m.name, m.parent_id, t.path, t.root
        FROM symbols m LEFT JOIN rust_item_paths t ON t.id = m.id AND t.name = m.name
        WHERE m.kind = 'impl' AND m.language = 'rust'
          AND (substr(m.signature, -length(m.name)-5) = 'impl ' || m.name OR
               (m.signature GLOB 'impl ' || m.name || '<*>'
                AND substr(m.signature, length(m.name)+6) NOT GLOB '*[^a-zA-Z0-9_<>,'']*'))
    ),
    file_imports AS MATERIALIZED (
        SELECT file.file_path, i.line, i.to_name, i.to_path
        FROM edges i INDEXED BY idx_edges_kind JOIN symbols file ON file.id = i.from_id
        WHERE i.kind = 'imports' AND file.kind = 'module' AND file.language = 'rust'
    ),
    rust_imports AS NOT MATERIALIZED (
        SELECT scope.id AS scope_id, i.to_name AS name, i.to_path AS path
        FROM symbols scope CROSS JOIN file_imports i ON i.file_path = scope.file_path
        WHERE i.line BETWEEN scope.line_start AND scope.line_end
          AND NOT EXISTS (SELECT 1 FROM symbols inner_scope INDEXED BY idx_symbols_parent
                          WHERE inner_scope.parent_id = scope.id
                            AND i.line BETWEEN inner_scope.line_start AND inner_scope.line_end)
    )";

const RUST_IMPACT_VISIBLE_SQL: &str = "
    target.language IS NOT 'rust' OR s.language IS NOT 'rust'
    OR s.file_path = target.file_path
    OR (instr('/' || target.file_path, '/src/') = 0 AND instr('/' || target.file_path, '/tests/') = 0)
    OR target.file_path GLOB '*/lib.rs' OR target.file_path GLOB '*/main.rs'
    OR target.file_path GLOB '*/mod.rs'
    OR substr(s.file_path, 1, length(target.file_path)-2)
        = substr(target.file_path, 1, length(target.file_path)-3) || '/'
    OR CASE
        WHEN target.kind = 'method' AND target.signature GLOB 'fn *' THEN
            NOT EXISTS (SELECT 1 FROM rust_inherent owner WHERE owner.id = target.parent_id)
        WHEN target.kind = 'impl' THEN NOT EXISTS (
            SELECT 1 FROM rust_inherent owner JOIN symbols t INDEXED BY idx_symbols_name
              ON t.name = owner.name AND t.parent_id = owner.parent_id
            WHERE owner.id = target.id AND t.kind IN ('struct', 'enum')
              AND t.signature GLOB t.kind || ' *'
        )
        WHEN target.kind = 'function' AND target.signature GLOB 'fn *' THEN 0
        ELSE 1
    END";

const RUST_IMPACT_METHOD_SQL: &str = "
    target.kind NOT IN ('method', 'function') OR target.language IS NOT 'rust'
    OR CASE
        WHEN s.language != 'rust' THEN target.decorators IS NOT NULL
            OR target.signature IS NULL OR instr(target.signature, 'extern') > 0
        WHEN e.target_kind = 'method' AND target.signature GLOB '*fn *(*)*'
             AND instr(target.signature, 'self') = 0 THEN
            NOT EXISTS (SELECT 1 FROM rust_inherent owner WHERE owner.id = target.parent_id)
        WHEN e.target_kind = 'scoped' AND e.to_type IS NOT NULL AND e.to_type != 'Self'
             AND e.to_path NOT GLOB 'Self::*' THEN
            NOT EXISTS (
                WITH RECURSIVE visible(id, binding) AS (
                    SELECT CASE WHEN m.kind = 'impl' THEN m.parent_id ELSE m.id END,
                           substr(e.to_path, 1, instr(e.to_path, '::')-1)
                    FROM symbols m WHERE m.id = s.parent_id
                    UNION
                    SELECT p.parent_id, v.binding
                    FROM visible v JOIN rust_parents p ON p.id = v.id
                    WHERE (SELECT count(*) = 1 AND min(i.scope_id) = v.id AND min(i.path) = 'super::*'
                           FROM rust_imports i WHERE i.scope_id IN (s.id, v.id)
                             AND i.name IN (v.binding, '*'))
                      AND NOT EXISTS (SELECT 1 FROM symbols local INDEXED BY idx_symbols_parent
                                      WHERE local.parent_id = v.id AND local.name = v.binding
                                        AND local.kind IN ('struct', 'enum', 'trait', 'mod'))
                )
                SELECT 1 FROM rust_inherent other
                JOIN symbols method INDEXED BY idx_symbols_parent ON method.parent_id = other.id
                WHERE other.name = e.to_type
                  AND (target.kind = 'function' OR EXISTS (
                      SELECT 1 FROM rust_inherent owner
                      WHERE owner.id = target.parent_id AND owner.name != other.name))
                  AND method.kind = 'method' AND method.name = e.to_name
                  AND ((e.to_path = other.path || '::' || e.to_name
                        AND substr(s.file_path, 1, length(other.root)) = other.root)
                    OR EXISTS (
                        SELECT 1 FROM visible v LEFT JOIN rust_parents p ON p.id = v.id
                        WHERE (
                            SELECT CASE count(*)
                                WHEN 0 THEN other.parent_id = v.id
                                    AND e.to_path = other.name || '::' || e.to_name
                                ELSE min(substr(s.file_path, 1, length(other.root)) = other.root
                                    AND CASE WHEN i.path GLOB 'super::*' THEN p.parent_path || substr(i.path, 6)
                                             ELSE i.path END || substr(e.to_path, length(i.name)+1)
                                        = other.path || '::' || e.to_name)
                            END
                            FROM rust_imports i
                            WHERE i.scope_id IN (s.id, v.id) AND i.name = v.binding
                        )
                    ))
                UNION ALL
                SELECT 1 FROM rust_inherent owner
                CROSS JOIN (
                    SELECT CASE count(*)
                        WHEN 0 THEN e.to_path
                        WHEN 1 THEN min(i.path) || '::' || e.to_name
                    END AS path
                    FROM visible v JOIN rust_imports i ON i.scope_id IN (s.id, v.id)
                    WHERE i.name = e.to_type AND e.to_path = e.to_type || '::' || e.to_name
                ) called
                JOIN rust_foreign_crates c ON c.name = substr(called.path, 1, instr(called.path, '::')-1)
                WHERE owner.id = target.parent_id AND owner.name != e.to_type
                  AND substr(called.path, -length(e.to_type)-length(e.to_name)-4)
                      = '::' || e.to_type || '::' || e.to_name
                  AND (c.consumer IS NULL OR (owner.root = c.consumer || 'src/' AND (
                      substr(s.file_path, 1, length(c.consumer)+6) = c.consumer || 'tests/'
                      OR (called.path != e.to_path AND substr(s.file_path, 1, length(owner.root)) = owner.root)
                  )))
                  AND NOT EXISTS (SELECT 1 FROM symbols m INDEXED BY idx_symbols_name
                                  WHERE m.file_path = s.file_path AND m.kind = 'mod' AND m.name = c.name)
                  AND NOT EXISTS (SELECT 1 FROM file_imports i
                                  WHERE i.file_path = s.file_path AND i.to_name = c.name)
            )
        ELSE 1
    END";

const RUST_IMPACT_TYPE_SQL: &str = "
    target.kind != 'mod' OR target.language IS NOT 'rust' OR s.language IS NOT 'rust'
    OR e.to_path NOT GLOB 'crate::*' OR e.to_path IS NULL
    OR NOT EXISTS (
        SELECT count(*) FROM rust_paths r WHERE r.name = e.to_name AND r.path = e.to_path
          AND r.modules != '' AND substr(s.file_path, 1, length(r.root)) = r.root
        HAVING count(DISTINCT r.parent_id) = 1 AND min(r.parent_id) != target.id
    )";

const RUST_IMPACT_NAME_SQL: &str = "
    target.kind != 'function' OR target.language IS NOT 'rust' OR
    CASE
        WHEN s.language != 'rust' THEN target.decorators IS NOT NULL
            OR target.signature IS NULL OR instr(target.signature, 'extern') > 0
        WHEN e.target_kind = 'scoped' AND e.to_path GLOB 'crate::*' THEN NOT EXISTS (
            SELECT count(*) FROM rust_paths r WHERE r.name = e.to_name AND r.path = e.to_path
              AND substr(s.file_path, 1, length(r.root)) = r.root
            HAVING count(*) = 1 AND min(r.id) != target.id
        )
        WHEN e.target_kind IN ('function', 'scoped') THEN
          (EXISTS (SELECT 1 FROM rust_imports i WHERE i.scope_id = s.id
                  AND i.name IN (e.to_name, e.to_type))
          OR (NOT EXISTS (
            SELECT count(*) FROM rust_locals local
            JOIN symbols enclosing ON enclosing.id = s.parent_id
            JOIN symbols scope ON scope.id = CASE WHEN enclosing.kind = 'impl'
                                              THEN enclosing.parent_id ELSE enclosing.id END
            WHERE local.name = e.to_name AND local.path = e.to_path
              AND (local.scope_id IN (s.id, scope.id) OR (
                local.scope_id = coalesce(scope.parent_id,
                    (SELECT parent_id FROM rust_parents p WHERE p.id = scope.id))
                AND (SELECT count(*) = 1 AND min(i.scope_id) = scope.id AND min(i.path) = 'super::*'
                     FROM rust_imports i WHERE i.scope_id IN (s.id, scope.id)
                       AND i.name IN (local.binding, '*'))
              ))
            HAVING max(local.id = target.id) = 0
          ) AND NOT EXISTS (
            SELECT count(*) FROM rust_imports i JOIN rust_paths r ON r.name = e.to_name AND r.path = i.path
            WHERE e.to_path = e.to_name AND i.scope_id = s.parent_id AND i.name = e.to_name
              AND substr(s.file_path, 1, length(r.root)) = r.root
            HAVING count(*) = 1 AND min(r.id) != target.id
          ))) AND NOT EXISTS (
            WITH called(path) AS MATERIALIZED (
                  SELECT CASE count(DISTINCT i.path)
                      WHEN 0 THEN e.to_path
                      WHEN 1 THEN min(i.path) || substr(e.to_path, length(i.name)+1)
                  END
                  FROM rust_imports i WHERE i.scope_id IN (s.id, s.parent_id)
                    AND i.name = substr(e.to_path, 1, instr(e.to_path || '::', '::')-1)
            )
            SELECT count(*) FROM called CROSS JOIN rust_external_paths r
            WHERE r.name = e.to_name
              AND substr(called.path, 1, length(r.crate_name)+2) = r.crate_name || '::'
              AND r.path = called.path
              AND substr(s.file_path, 1, length(r.consumer)) = r.consumer
              AND (substr(s.file_path, length(r.consumer)+1) GLOB 'src/*'
                   OR substr(s.file_path, length(r.consumer)+1) GLOB 'tests/*')
              AND NOT EXISTS (SELECT 1 FROM symbols m INDEXED BY idx_symbols_name
                              WHERE m.file_path = s.file_path AND m.kind = 'mod'
                                AND m.name = r.crate_name)
            HAVING count(DISTINCT r.id) = 1 AND min(r.id) != target.id
          )
        ELSE 1
    END";

// Aggregate compatible target classes before expanding individual definitions.
// A common method name must cost O(call sites + definitions), not their product.
fn reference_groups_ctes() -> String {
    format!(
        "target_groups AS MATERIALIZED (
             SELECT DISTINCT name, kind FROM symbols
         ), target_refs(nm, target_kind, from_id, kind) AS (
             SELECT target.name, target.kind, e.from_id, e.kind
             FROM target_groups target
             CROSS JOIN edges e INDEXED BY idx_edges_to_name
             WHERE e.to_name = target.name AND ({EDGE_NAME_MATCH_SQL})
             UNION ALL
             SELECT target.name, target.kind, e.from_id, e.kind
             FROM target_groups target
             CROSS JOIN edges e INDEXED BY idx_edges_to_type
             WHERE e.to_type = target.name AND e.to_type IS NOT NULL AND e.to_type <> ''
               AND ({EDGE_TYPE_MATCH_SQL})
         )"
    )
}

fn unreferenced_candidates_sql() -> String {
    let references = reference_groups_ctes();
    format!(
        "WITH {references}, referenced_symbols AS (
             SELECT DISTINCT nm, target_kind FROM target_refs
         ),
         candidates AS (
             SELECT {SYMBOL_COLS_S}
             FROM symbols s
             LEFT JOIN referenced_symbols r ON r.nm = s.name AND r.target_kind = s.kind
             WHERE r.nm IS NULL
               AND (?1 IS NULL OR s.kind = ?1)
               AND (?2 IS NULL OR s.language = ?2)
               AND s.kind != 'module'
               AND (?1 IS NOT NULL OR s.kind != 'constant')
               AND lower(s.name) != 'main'
               AND NOT (substr(s.name, 1, 5) = 'test_' AND s.production = 0)
               AND (s.decorators IS NULL OR (
                   s.decorators NOT LIKE '%,fixture,%'
                   AND s.decorators NOT LIKE '%,pytest.fixture,%'
                   AND s.decorators NOT LIKE '%,parametrize,%'
                   AND s.decorators NOT LIKE '%,pytest.mark.parametrize,%'
                   AND s.decorators NOT LIKE '%,pytest.mark.%'
                   AND s.decorators NOT LIKE '%.route,%'
                   AND s.decorators NOT LIKE '%.get,%'
                   AND s.decorators NOT LIKE '%.post,%'
                   AND s.decorators NOT LIKE '%.put,%'
                   AND s.decorators NOT LIKE '%.delete,%'
                   AND s.decorators NOT LIKE '%.patch,%'
                   AND s.decorators NOT LIKE '%.websocket,%'
                   AND s.decorators NOT LIKE '%triton.jit,%'
                   AND s.decorators NOT LIKE '%numba.jit,%'
                   AND s.decorators NOT LIKE '%numba.njit,%'
                   AND s.decorators NOT LIKE '%nb.njit,%'
                   AND s.decorators NOT LIKE '%,jit,%'
                   AND s.decorators NOT LIKE '%,njit,%'
                   AND s.decorators NOT LIKE '%celery.task,%'
                   AND s.decorators NOT LIKE '%shared_task,%'
                   AND s.decorators NOT LIKE '%,task,%'
                   AND s.decorators NOT LIKE '%click.command,%'
                   AND s.decorators NOT LIKE '%click.group,%'
                   AND s.decorators NOT LIKE '%,command,%'
                   AND s.decorators NOT LIKE '%,callback,%'
                   AND s.decorators NOT LIKE '%,test,%'
                   AND s.decorators NOT LIKE '%,tokio::test,%'
                   AND s.decorators NOT LIKE '%,tokio::main,%'
                   AND s.decorators NOT LIKE '%,async_std::main,%'
                   AND s.decorators NOT LIKE '%,async_std::test,%'
                   AND s.decorators NOT LIKE '%,Fact,%'
                   AND s.decorators NOT LIKE '%,Theory,%'
                   AND s.decorators NOT LIKE '%,Test,%'
                   AND s.decorators NOT LIKE '%,TestMethod,%'
                   AND s.decorators NOT LIKE '%,TestCase,%'
                   AND s.decorators NOT LIKE '%,TestFixture,%'
                   AND s.decorators NOT LIKE '%,SetUp,%'
                   AND s.decorators NOT LIKE '%,TearDown,%'
                   AND s.decorators NOT LIKE '%,OneTimeSetUp,%'
                   AND s.decorators NOT LIKE '%,OneTimeTearDown,%'
                   AND s.decorators NOT LIKE '%,TestInitialize,%'
                   AND s.decorators NOT LIKE '%,TestCleanup,%'
                   AND s.decorators NOT LIKE '%,ClassInitialize,%'
                   AND s.decorators NOT LIKE '%,ClassCleanup,%'
                   AND s.decorators NOT LIKE '%,HttpGet,%'
                   AND s.decorators NOT LIKE '%,HttpPost,%'
                   AND s.decorators NOT LIKE '%,HttpPut,%'
                   AND s.decorators NOT LIKE '%,HttpDelete,%'
                   AND s.decorators NOT LIKE '%,HttpPatch,%'
                   AND s.decorators NOT LIKE '%,Route,%'
                   AND s.decorators NOT LIKE '%,Benchmark,%'
                   AND s.decorators NOT LIKE '%,GlobalSetup,%'
                   AND s.decorators NOT LIKE '%,GlobalCleanup,%'
                   AND s.decorators NOT LIKE '%,Override,%'
                   AND s.decorators NOT LIKE '%,ParameterizedTest,%'
                   AND s.decorators NOT LIKE '%,RepeatedTest,%'
                   AND s.decorators NOT LIKE '%,TestFactory,%'
                   AND s.decorators NOT LIKE '%,BeforeEach,%'
                   AND s.decorators NOT LIKE '%,AfterEach,%'
                   AND s.decorators NOT LIKE '%,BeforeAll,%'
                   AND s.decorators NOT LIKE '%,AfterAll,%'
                   AND s.decorators NOT LIKE '%,Before,%'
                   AND s.decorators NOT LIKE '%,After,%'
                   AND s.decorators NOT LIKE '%,BeforeMethod,%'
                   AND s.decorators NOT LIKE '%,AfterMethod,%'
                   AND s.decorators NOT LIKE '%,BeforeClass,%'
                   AND s.decorators NOT LIKE '%,AfterClass,%'
                   AND s.decorators NOT LIKE '%,RequestMapping,%'
                   AND s.decorators NOT LIKE '%,GetMapping,%'
                   AND s.decorators NOT LIKE '%,PostMapping,%'
                   AND s.decorators NOT LIKE '%,PutMapping,%'
                   AND s.decorators NOT LIKE '%,DeleteMapping,%'
                   AND s.decorators NOT LIKE '%,PatchMapping,%'
                   AND s.decorators NOT LIKE '%,Bean,%'
                   AND s.decorators NOT LIKE '%,Scheduled,%'
                   AND s.decorators NOT LIKE '%,EventListener,%'
                   AND s.decorators NOT LIKE '%,DataProvider,%'
                   AND s.decorators NOT LIKE '%,TestDox,%'
                   AND s.decorators NOT LIKE '%,Group,%'
                   AND s.decorators NOT LIKE '%,AsCommand,%'
                   AND s.decorators NOT LIKE '%,AsController,%'
                   AND s.decorators NOT LIKE '%,AsEventListener,%'
                   AND s.decorators NOT LIKE '%,On,%'
               ))
               AND (
                   ?4 = 'root'
                   OR (?4 = 'file' AND s.file_path = ?3)
                   OR (
                       ?4 = 'directory'
                       AND substr(s.file_path, 1, length(?3) + 1) = ?3 || '/'
                   )
               )
               AND (?5 = 0 OR s.production = 1)
         )"
    )
}

fn maybe_production_symbol_filter(enabled: bool, alias: &str) -> String {
    if enabled {
        format!("AND {alias}.production = 1")
    } else {
        String::new()
    }
}

fn normalize_repo_relative(path: &str) -> Option<String> {
    let mut components: Vec<&str> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            value => components.push(value),
        }
    }
    (!components.is_empty()).then(|| components.join("/"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub indexed_at: i64,
    pub symbol_count: u32,
}

pub(crate) type ImportRow = (String, Option<String>, u32);
pub(crate) type CountedImportRows = (u32, Vec<ImportRow>);
pub(crate) type CalleeRow = (String, u32);
pub(crate) type CountedCalleeRows = (u32, Vec<CalleeRow>);
pub(crate) type CentralityRow = (Symbol, u32, u32);
pub(crate) type CountedCentralityRows = (u32, Vec<CentralityRow>);

/// One durable project-history artifact ready for the derived FTS5 corpus.
/// Markdown files remain authoritative; this row is only a rebuildable search view.
#[derive(Debug, Clone)]
pub struct ProjectHistoryEntry {
    pub path: String,
    pub kind: String,
    pub title: String,
    pub body: String,
}

/// One result from `mmcg_tasks` — a matched task-spec with snippet + score.
#[derive(Debug, Clone, Serialize)]
pub struct TaskSpecHit {
    pub path: String,
    pub title: String,
    /// Body excerpt around the matched terms with `«match»` highlights.
    pub excerpt: String,
    /// FTS5 BM25 score — lower = better match (negative is normal).
    pub score: f64,
}

/// One observed match from the derived project-history corpus.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectHistoryHit {
    pub path: String,
    pub kind: String,
    pub title: String,
    /// Body excerpt around matched terms with `«match»` highlights.
    pub excerpt: String,
    /// FTS5 BM25 score — lower = better match (negative is normal).
    pub score: f64,
    /// Source lexemes highlighted by the same FTS5 query that selected this
    /// row. Kept out of the public history response; bounded briefs use it as
    /// typed match evidence without returning a title or excerpt.
    #[serde(skip)]
    pub(crate) matched_terms: Vec<String>,
}

/// One direct FTS match in a Markdown section, with source line boundaries.
#[derive(Debug, Clone, Serialize)]
pub struct DocumentSectionHit {
    pub path: String,
    pub kind: String,
    pub section_id: String,
    pub heading: String,
    pub start_line: u32,
    pub end_line: u32,
    pub excerpt: String,
    pub score: f64,
}

/// A bounded source excerpt from the indexed root CONTEXT.md. This is a
/// project-profile input, not an accepted project claim.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectContextSection {
    pub section_id: String,
    pub heading: String,
    pub heading_truncated: bool,
    pub start_line: u32,
    pub end_line: u32,
    pub excerpt: String,
    pub excerpt_truncated: bool,
    pub section_citation: String,
}

fn project_context_section_row(
    row: &rusqlite::Row<'_>,
) -> SqlResult<(ProjectContextSection, bool)> {
    let excerpt: String = row.get(4)?;
    let body: String = row.get(6)?;
    let heading: String = row.get(1)?;
    let start_line = row.get::<_, i64>(2)? as u32;
    let end_line = row.get::<_, i64>(3)? as u32;
    let excerpt_truncated = excerpt != body;
    let section = ProjectContextSection {
        section_id: row.get(0)?,
        heading: heading.chars().take(240).collect(),
        heading_truncated: heading.chars().count() > 240,
        start_line,
        end_line,
        excerpt: excerpt.chars().take(400).collect(),
        excerpt_truncated: excerpt_truncated || row.get::<_, i64>(5)? != 0,
        section_citation: format!("CONTEXT.md:{start_line}-{end_line}"),
    };
    let secret_like = crate::indexer::secret_like_documentation(&body)
        || crate::indexer::secret_like_documentation(&heading);
    Ok((section, secret_like))
}

fn safe_project_context_sections(
    rows: impl IntoIterator<Item = SqlResult<(ProjectContextSection, bool)>>,
    top: u32,
) -> SqlResult<(u32, Vec<ProjectContextSection>)> {
    let mut unsafe_omitted = 0u32;
    let mut observed = Vec::new();
    for row in rows {
        let (section, unsafe_section) = row?;
        if unsafe_section {
            unsafe_omitted += 1;
        } else if observed.len() < top as usize {
            observed.push(section);
        }
    }
    Ok((unsafe_omitted, observed))
}

pub(crate) type CountedProjectHistoryHits = (u32, Vec<ProjectHistoryHit>);

#[derive(Debug, Clone)]
struct ConceptDocument {
    name_search: String,
    path_search: String,
    path_sort: String,
    signature_search: String,
    documentation_search: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ConceptStoreHit {
    pub name: String,
    pub kind: String,
    pub language: Option<String>,
    pub path: String,
    pub line: u32,
    pub signature_shape: String,
    pub name_matched: bool,
    pub path_matched: bool,
    pub signature_matched: bool,
    pub documentation_matched: bool,
    pub score: f64,
    pub matched_term_mask: u32,
}

// Test scopes are syntactic evidence. Only the canonical single cfg(test)
// module attribute is recognized; compound cfg expressions remain unclassified.
// Follow parent IDs through their index: the language index would rescan all
// Rust declarations for every node while expanding test scopes.
fn concept_test_filter(include_tests: bool) -> &'static str {
    if include_tests {
        "1"
    } else {
        "s.id NOT IN (
            WITH RECURSIVE test_scope(id) AS (
                SELECT id FROM symbols
                WHERE language = 'rust' AND (
                    instr(COALESCE(decorators, ''), ',test,') > 0
                    OR instr(COALESCE(decorators, ''), ',rstest,') > 0
                    OR COALESCE(decorators, '') GLOB '*::test,*'
                    OR (kind = 'mod' AND decorators = ',cfg,'
                        AND length(CAST(signature AS BLOB)) <= 65536
                        AND substr(replace(replace(replace(replace(signature,
                            ' ', ''), char(9), ''), char(10), ''), char(13), ''),
                            1, 12) = '#[cfg(test)]')
                )
                UNION
                SELECT child.id FROM symbols child INDEXED BY idx_symbols_parent
                JOIN test_scope parent ON child.parent_id = parent.id
                WHERE child.language = 'rust'
            ) SELECT id FROM test_scope
        )"
    }
}

const CONCEPT_HIT_COLUMNS: &str = "s.name, s.kind, s.language, s.file_path,
    s.line_start, c.signature_search,
    instr(highlight(symbol_concepts_fts, 0, char(30), char(31)), char(30)) > 0,
    instr(highlight(symbol_concepts_fts, 1, char(30), char(31)), char(30)) > 0,
    instr(highlight(symbol_concepts_fts, 2, char(30), char(31)), char(30)) > 0,
    instr(highlight(symbol_concepts_fts, 3, char(30), char(31)), char(30)) > 0,
    bm25(symbol_concepts_fts, 10.0, 4.0, 2.0, 1.0) AS score";

fn concept_store_hit(row: &rusqlite::Row<'_>) -> SqlResult<ConceptStoreHit> {
    Ok(ConceptStoreHit {
        name: row.get(0)?,
        kind: row.get(1)?,
        language: row.get(2)?,
        path: row.get(3)?,
        line: row.get(4)?,
        signature_shape: row.get(5)?,
        name_matched: row.get(6)?,
        path_matched: row.get(7)?,
        signature_matched: row.get(8)?,
        documentation_matched: row.get(9)?,
        score: row.get(10)?,
        matched_term_mask: row.get(11)?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConceptFinalizeStats {
    pub rows: u32,
    pub orphans_purged: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConceptDocumentationStats {
    pub indexed_documents: u32,
    pub secret_omitted: u32,
    pub size_omitted: u32,
    pub unsupported_language_files: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingConceptDocumentation {
    pub symbol_index: usize,
    pub documentation_search: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PendingConceptCorpus {
    pub language_supported: bool,
    pub documents: Vec<PendingConceptDocumentation>,
    pub secret_omitted: u32,
    pub size_omitted: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedConceptDocumentation {
    pub value: String,
    pub truncated: bool,
}

/// Characters a normalized concept search term may contain. This is the single
/// contract shared by the term producer ([`lowercase_concept`]) and the commit-time
/// validator ([`valid_documentation_search`]).
fn concept_term_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Lowercase a run of identifier characters into a search term, dropping anything
/// outside the [`concept_term_char`] contract. `char::to_lowercase` can expand a
/// single alphanumeric scalar into a base letter plus a combining mark (Turkish
/// `İ` → `i` + U+0307, COMBINING DOT ABOVE). The mark is not `is_alphanumeric`, so
/// leaving it in produced a term the validator rejected, failing the whole file's
/// commit and leaving the index stale.
fn lowercase_concept(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|character| concept_term_char(*character))
        .collect()
}

fn push_concept_term(term: String, seen: &mut HashSet<String>, terms: &mut Vec<String>) {
    if !term.is_empty() && seen.insert(term.clone()) {
        terms.push(term);
    }
}

fn split_concept_identifier(
    value: &[char],
    retain_components: bool,
    seen: &mut HashSet<String>,
    terms: &mut Vec<String>,
) {
    if value.is_empty() {
        return;
    }
    let joined = lowercase_concept(
        &value
            .iter()
            .filter(|character| **character != '_' && **character != '-')
            .collect::<String>(),
    );
    push_concept_term(joined, seen, terms);

    for part in value.split(|character| matches!(character, '_' | '-')) {
        if part.is_empty() {
            continue;
        }
        // A compound component remains searchable as one query requirement,
        // even when its camel/acronym spelling also has smaller parts.
        if retain_components {
            push_concept_term(
                lowercase_concept(&part.iter().collect::<String>()),
                seen,
                terms,
            );
        }
        let mut start = 0usize;
        for index in 1..part.len() {
            let previous = part[index - 1];
            let current = part[index];
            let next = part.get(index + 1).copied();
            let lower_to_upper = previous.is_lowercase() && current.is_uppercase();
            let acronym_to_word = previous.is_uppercase()
                && current.is_uppercase()
                && next.is_some_and(char::is_lowercase);
            let letter_to_digit = previous.is_alphabetic() && current.is_numeric();
            let digit_to_letter = previous.is_numeric() && current.is_alphabetic();
            if lower_to_upper || acronym_to_word || letter_to_digit || digit_to_letter {
                push_concept_term(
                    lowercase_concept(&part[start..index].iter().collect::<String>()),
                    seen,
                    terms,
                );
                start = index;
            }
        }
        push_concept_term(
            lowercase_concept(&part[start..].iter().collect::<String>()),
            seen,
            terms,
        );
    }
}

fn normalized_concept_terms(
    value: &str,
    formatting_whitespace: bool,
    retain_components: bool,
    deduplicate: bool,
) -> Option<Vec<String>> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    let mut identifier = Vec::new();
    for character in value.chars() {
        if character.is_control() {
            if formatting_whitespace && matches!(character, '\r' | '\n' | '\t') {
                split_concept_identifier(&identifier, retain_components, &mut seen, &mut terms);
                identifier.clear();
                continue;
            }
            return None;
        }
        if character.is_alphanumeric() || matches!(character, '_' | '-') {
            if identifier.is_empty() && !deduplicate {
                seen.clear();
            }
            identifier.push(character);
        } else {
            split_concept_identifier(&identifier, retain_components, &mut seen, &mut terms);
            identifier.clear();
        }
    }
    split_concept_identifier(&identifier, retain_components, &mut seen, &mut terms);
    Some(terms)
}

/// Query normalization retains every requirement used for candidate admission.
pub(crate) fn concept_terms(value: &str) -> Option<Vec<String>> {
    normalized_concept_terms(value, false, false, true)
}

/// Grammatical glue has no partial-ranking weight when other terms survive.
/// Admission still requires the original terms and threshold.
pub(crate) fn informative_concept_terms(terms: Vec<String>) -> Vec<String> {
    let informative = terms
        .iter()
        .filter(|term| {
            !matches!(
                term.as_str(),
                "a" | "an"
                    | "the"
                    | "this"
                    | "that"
                    | "these"
                    | "those"
                    | "to"
                    | "for"
                    | "of"
                    | "from"
                    | "in"
                    | "on"
                    | "at"
                    | "by"
                    | "with"
                    | "into"
                    | "onto"
                    | "as"
                    | "is"
                    | "are"
                    | "be"
                    | "been"
                    | "being"
                    | "was"
                    | "were"
                    | "it"
                    | "its"
                    | "their"
                    | "our"
                    | "your"
                    | "i"
                    | "we"
                    | "you"
                    | "me"
                    | "us"
                    | "please"
                    | "how"
                    | "where"
                    | "which"
                    | "and"
                    | "when"
                    | "whether"
                    | "than"
                    | "rather"
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    if informative.is_empty() {
        terms
    } else {
        informative
    }
}

/// Use SQLite's index tokenizer to collapse equivalent query terms. A bounded
/// scratch database keeps this available when the serving index is read-only.
pub(crate) fn distinct_concept_query_terms(terms: &[String]) -> SqlResult<Vec<String>> {
    let tokenizer = Connection::open_in_memory()?;
    tokenizer.execute_batch(
        "CREATE TABLE symbols(id INTEGER PRIMARY KEY);
         CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    tokenizer.execute_batch(CONCEPT_SCHEMA_DDL)?;
    tokenizer.execute_batch(
        "CREATE VIRTUAL TABLE query_tokens USING fts5vocab(symbol_concepts_fts, instance);",
    )?;
    for (index, term) in terms.iter().enumerate() {
        tokenizer.execute("INSERT INTO symbols(id) VALUES (?1)", [(index + 1) as u32])?;
        tokenizer.execute(
            "INSERT INTO symbol_concepts(
                 symbol_id, name_search, path_search, path_sort,
                 signature_search, documentation_search
             ) VALUES (?1, ?2, '', '', '', '')",
            params![(index + 1) as u32, term],
        )?;
    }
    let mut tokens = vec![Vec::<String>::new(); terms.len()];
    let mut statement =
        tokenizer.prepare("SELECT doc, term FROM query_tokens ORDER BY doc, offset")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let document: u32 = row.get(0)?;
        tokens[document as usize - 1].push(row.get(1)?);
    }
    let mut seen = HashSet::new();
    Ok(terms
        .iter()
        .zip(tokens)
        .filter_map(|(term, tokens)| {
            // A term with no FTS tokens must remain an unmet query condition.
            (tokens.is_empty() || seen.insert(tokens)).then(|| term.clone())
        })
        .collect())
}

fn concept_index_terms(value: &str) -> Option<Vec<String>> {
    normalized_concept_terms(value, true, true, true)
}

pub(crate) fn concept_operation_search(value: &str) -> Option<String> {
    // Keep expansions unique within each identifier, but preserve repeated
    // source occurrences so BM25 can distinguish an operation's main object.
    normalized_concept_terms(value, true, true, false).map(|terms| terms.join(" "))
}

fn concept_path_sort(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => output.push('/'),
            character if character.is_control() => {
                output.push_str(&format!("\\u{:06x}", character as u32));
            }
            character => output.extend(character.to_lowercase()),
        }
    }
    output
}

#[derive(Clone, Copy, Default)]
struct SignatureDialect {
    hash_line_comments: bool,
    nested_block_comments: bool,
    csharp_raw_strings: bool,
    interpolated_strings: bool,
    javascript_regex: bool,
    python_syntax: bool,
    php_heredoc: bool,
    cpp_operators: bool,
}

fn signature_dialect(path: &str) -> SignatureDialect {
    let language = crate::indexer::guess_language_for(path).unwrap_or_default();
    SignatureDialect {
        hash_line_comments: matches!(language, "python" | "php"),
        nested_block_comments: language == "rust",
        csharp_raw_strings: language == "csharp",
        interpolated_strings: matches!(language, "python" | "csharp"),
        javascript_regex: matches!(language, "javascript" | "typescript" | "tsx" | "vue"),
        python_syntax: language == "python",
        php_heredoc: language == "php",
        cpp_operators: language == "cpp",
    }
}

fn php_heredoc_signature_end(characters: &[char], start: usize) -> Option<usize> {
    if characters.get(start..start + 3) != Some(&['<', '<', '<']) {
        return None;
    }
    let mut cursor = start + 3;
    while characters
        .get(cursor)
        .is_some_and(|character| matches!(character, ' ' | '\t'))
    {
        cursor += 1;
    }
    let quote = characters
        .get(cursor)
        .copied()
        .filter(|character| matches!(character, '\'' | '"'));
    if quote.is_some() {
        cursor += 1;
    }
    let label_start = cursor;
    while characters
        .get(cursor)
        .is_some_and(|character| character.is_alphanumeric() || *character == '_')
    {
        cursor += 1;
    }
    if cursor == label_start {
        return Some(characters.len());
    }
    let label = &characters[label_start..cursor];
    if let Some(quote) = quote {
        if characters.get(cursor) != Some(&quote) {
            return Some(characters.len());
        }
        cursor += 1;
    }
    while characters
        .get(cursor)
        .is_some_and(|character| !matches!(character, '\r' | '\n'))
    {
        cursor += 1;
    }
    if characters.get(cursor) == Some(&'\r') {
        cursor += 1;
    }
    if characters.get(cursor) == Some(&'\n') {
        cursor += 1;
    } else {
        return Some(characters.len());
    }

    while cursor < characters.len() {
        let mut candidate = cursor;
        while characters
            .get(candidate)
            .is_some_and(|character| matches!(character, ' ' | '\t'))
        {
            candidate += 1;
        }
        if characters.get(candidate..candidate + label.len()) == Some(label) {
            candidate += label.len();
            while characters
                .get(candidate)
                .is_some_and(|character| matches!(character, ' ' | '\t'))
            {
                candidate += 1;
            }
            if characters.get(candidate) == Some(&';') {
                candidate += 1;
                while characters
                    .get(candidate)
                    .is_some_and(|character| matches!(character, ' ' | '\t'))
                {
                    candidate += 1;
                }
            }
            if characters.get(candidate) == Some(&',') {
                return Some(candidate);
            }
            if characters
                .get(candidate)
                .is_none_or(|character| matches!(character, '\r' | '\n'))
            {
                if characters.get(candidate) == Some(&'\r') {
                    candidate += 1;
                }
                if characters.get(candidate) == Some(&'\n') {
                    candidate += 1;
                }
                return Some(candidate);
            }
        }
        while characters
            .get(cursor)
            .is_some_and(|character| !matches!(character, '\r' | '\n'))
        {
            cursor += 1;
        }
        if characters.get(cursor) == Some(&'\r') {
            cursor += 1;
        }
        if characters.get(cursor) == Some(&'\n') {
            cursor += 1;
        }
    }
    Some(characters.len())
}

fn quoted_signature_end(characters: &[char], start: usize, dialect: SignatureDialect) -> usize {
    let quote = characters[start];
    let quote_run = characters[start..]
        .iter()
        .take_while(|character| **character == quote)
        .count();
    let csharp_raw = dialect.csharp_raw_strings && quote_run >= 3;
    let width = if csharp_raw {
        quote_run
    } else if quote_run >= 3 {
        3
    } else {
        1
    };
    let mut prefix_start = start;
    while prefix_start > 0
        && start - prefix_start < 3
        && matches!(
            characters[prefix_start - 1],
            'f' | 'F' | 'r' | 'R' | '$' | '@'
        )
    {
        prefix_start -= 1;
    }
    let prefix = characters[prefix_start..start]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    let prefix_boundary = prefix_start == 0
        || !characters[prefix_start - 1].is_alphanumeric() && characters[prefix_start - 1] != '_';
    let interpolated = dialect.interpolated_strings
        && prefix_boundary
        && (dialect.python_syntax && matches!(prefix.as_str(), "f" | "fr" | "rf")
            || dialect.csharp_raw_strings && matches!(prefix.as_str(), "$" | "$@" | "@$"));
    let doubled_quote_escape = dialect.csharp_raw_strings && prefix.contains('@');
    let mut interpolation_depth = 0usize;
    let mut index = start + width;
    while index < characters.len() {
        if !csharp_raw && characters[index] == '\\' {
            index = index.saturating_add(2);
            continue;
        }
        if interpolated && width == 1 {
            if interpolation_depth > 0 && matches!(characters[index], '\'' | '"') {
                index = quoted_signature_end(characters, index, SignatureDialect::default());
                continue;
            }
            match characters[index] {
                '{' if characters.get(index + 1) == Some(&'{') => {
                    index += 2;
                    continue;
                }
                '{' => {
                    interpolation_depth += 1;
                    index += 1;
                    continue;
                }
                '}' if characters.get(index + 1) == Some(&'}') => {
                    index += 2;
                    continue;
                }
                '}' if interpolation_depth > 0 => {
                    interpolation_depth -= 1;
                    index += 1;
                    continue;
                }
                _ => {}
            }
        }
        if interpolation_depth == 0
            && (0..width).all(|offset| characters.get(index + offset) == Some(&quote))
        {
            if doubled_quote_escape && characters.get(index + width) == Some(&quote) {
                index += width + 1;
                continue;
            }
            return index + width;
        }
        index += 1;
    }
    characters.len()
}

fn rust_raw_signature_end(characters: &[char], start: usize) -> Option<usize> {
    let boundary =
        start == 0 || !characters[start - 1].is_alphanumeric() && characters[start - 1] != '_';
    if !boundary {
        return None;
    }
    let mut cursor = start;
    if matches!(characters.get(cursor), Some('b' | 'c')) {
        cursor += 1;
    }
    if characters.get(cursor) != Some(&'r') {
        return None;
    }
    cursor += 1;
    let hashes_start = cursor;
    while characters.get(cursor) == Some(&'#') && cursor - hashes_start <= 255 {
        cursor += 1;
    }
    let hashes = cursor - hashes_start;
    if hashes > 255 || characters.get(cursor) != Some(&'"') {
        return None;
    }
    cursor += 1;
    while cursor < characters.len() {
        if characters[cursor] == '"'
            && (0..hashes).all(|offset| characters.get(cursor + 1 + offset) == Some(&'#'))
        {
            return Some(cursor + 1 + hashes);
        }
        cursor += 1;
    }
    Some(characters.len())
}

fn cpp_raw_signature_end(characters: &[char], start: usize) -> Option<usize> {
    let boundary =
        start == 0 || !characters[start - 1].is_alphanumeric() && characters[start - 1] != '_';
    if !boundary {
        return None;
    }
    let raw_prefix_end = match characters.get(start..) {
        Some(['R', '"', ..]) => start + 1,
        Some(['L' | 'u' | 'U', 'R', '"', ..]) => start + 2,
        Some(['u', '8', 'R', '"', ..]) => start + 3,
        _ => return None,
    };
    let mut open = raw_prefix_end + 1;
    while open < characters.len()
        && open - (raw_prefix_end + 1) <= 16
        && characters[open] != '('
        && !characters[open].is_whitespace()
        && !matches!(characters[open], '\\' | ')')
    {
        open += 1;
    }
    if open - (raw_prefix_end + 1) > 16 || characters.get(open) != Some(&'(') {
        return None;
    }
    let delimiter = &characters[raw_prefix_end + 1..open];
    let mut cursor = open + 1;
    while cursor < characters.len() {
        if characters[cursor] == ')'
            && characters.get(cursor + 1..cursor + 1 + delimiter.len()) == Some(delimiter)
            && characters.get(cursor + 1 + delimiter.len()) == Some(&'"')
        {
            return Some(cursor + 2 + delimiter.len());
        }
        cursor += 1;
    }
    Some(characters.len())
}

fn raw_signature_end(
    characters: &[char],
    start: usize,
    dialect: SignatureDialect,
) -> Option<usize> {
    // Python raw strings still escape quotes, unlike Rust/C++ raw strings.
    if dialect.python_syntax {
        return None;
    }
    rust_raw_signature_end(characters, start).or_else(|| cpp_raw_signature_end(characters, start))
}

fn template_signature_end(characters: &[char], start: usize) -> Option<usize> {
    if characters.get(start) != Some(&'`') {
        return None;
    }

    #[derive(Clone, Copy)]
    enum Mode {
        Template,
        Expression { depth: usize, regex_allowed: bool },
    }

    let mut modes = vec![Mode::Template];
    let mut index = start + 1;
    while index < characters.len() {
        match modes.last().copied().unwrap_or(Mode::Template) {
            Mode::Template => match characters[index] {
                '\\' => index = index.saturating_add(2),
                '$' if characters.get(index + 1) == Some(&'{') => {
                    modes.push(Mode::Expression {
                        depth: 1,
                        regex_allowed: true,
                    });
                    index += 2;
                }
                '`' => {
                    modes.pop();
                    index += 1;
                    if modes.is_empty() {
                        return Some(index);
                    }
                }
                _ => index += 1,
            },
            Mode::Expression {
                depth,
                regex_allowed,
            } => {
                if let Some(end) = comment_signature_end(
                    characters,
                    index,
                    SignatureDialect {
                        javascript_regex: true,
                        ..SignatureDialect::default()
                    },
                ) {
                    index = end;
                    continue;
                }
                if matches!(characters[index], '\'' | '"') {
                    index = quoted_signature_end(characters, index, SignatureDialect::default());
                    *modes.last_mut().expect("template expression exists") = Mode::Expression {
                        depth,
                        regex_allowed: false,
                    };
                    continue;
                }
                if characters[index].is_alphabetic() || matches!(characters[index], '_' | '$') {
                    let token_start = index;
                    index += 1;
                    while characters.get(index).is_some_and(|character| {
                        character.is_alphanumeric() || matches!(character, '_' | '$')
                    }) {
                        index += 1;
                    }
                    let token = characters[token_start..index].iter().collect::<String>();
                    *modes.last_mut().expect("template expression exists") = Mode::Expression {
                        depth,
                        regex_allowed: matches!(
                            token.as_str(),
                            "await"
                                | "case"
                                | "delete"
                                | "do"
                                | "else"
                                | "in"
                                | "instanceof"
                                | "new"
                                | "of"
                                | "return"
                                | "throw"
                                | "typeof"
                                | "void"
                                | "yield"
                        ),
                    };
                    continue;
                }
                match characters[index] {
                    '`' => {
                        *modes.last_mut().expect("template expression exists") = Mode::Expression {
                            depth,
                            regex_allowed: false,
                        };
                        modes.push(Mode::Template);
                        index += 1;
                    }
                    '{' => {
                        *modes.last_mut().expect("template mode exists") = Mode::Expression {
                            depth: depth + 1,
                            regex_allowed: true,
                        };
                        index += 1;
                    }
                    '}' if depth == 1 => {
                        modes.pop();
                        index += 1;
                    }
                    '}' => {
                        *modes.last_mut().expect("template mode exists") = Mode::Expression {
                            depth: depth - 1,
                            regex_allowed: false,
                        };
                        index += 1;
                    }
                    '/' => {
                        if regex_allowed {
                            if let Some(end) = js_regex_signature_end(characters, index) {
                                index = end;
                                *modes.last_mut().expect("template expression exists") =
                                    Mode::Expression {
                                        depth,
                                        regex_allowed: false,
                                    };
                                continue;
                            }
                        }
                        index += 1;
                        *modes.last_mut().expect("template expression exists") = Mode::Expression {
                            depth,
                            regex_allowed: true,
                        };
                    }
                    '(' | '[' | ',' | ':' | '?' | '!' | '&' | '|' | '+' | '-' | '*' | '%' | '^'
                    | '~' | '=' => {
                        index += 1;
                        *modes.last_mut().expect("template expression exists") = Mode::Expression {
                            depth,
                            regex_allowed: true,
                        };
                    }
                    ')' | ']' => {
                        index += 1;
                        *modes.last_mut().expect("template expression exists") = Mode::Expression {
                            depth,
                            regex_allowed: false,
                        };
                    }
                    character if character.is_whitespace() => index += 1,
                    _ => {
                        index += 1;
                        *modes.last_mut().expect("template expression exists") = Mode::Expression {
                            depth,
                            regex_allowed: false,
                        };
                    }
                }
            }
        }
    }
    Some(characters.len())
}

fn comment_signature_end(
    characters: &[char],
    start: usize,
    dialect: SignatureDialect,
) -> Option<usize> {
    match (characters.get(start), characters.get(start + 1)) {
        (Some('#'), _) if dialect.hash_line_comments => {
            let content_start = start + 1;
            Some(
                characters[content_start..]
                    .iter()
                    .position(|character| matches!(character, '\r' | '\n'))
                    .map_or(characters.len(), |offset| content_start + offset),
            )
        }
        (Some('/'), Some('/')) if !dialect.python_syntax => {
            let content_start = start + usize::from(characters[start] == '/') + 1;
            Some(
                characters[content_start..]
                    .iter()
                    .position(|character| matches!(character, '\r' | '\n'))
                    .map_or(characters.len(), |offset| content_start + offset),
            )
        }
        (Some('/'), Some('*')) if !dialect.python_syntax => {
            let mut index = start + 2;
            let mut depth = 1usize;
            while index + 1 < characters.len() {
                if dialect.nested_block_comments
                    && characters[index] == '/'
                    && characters[index + 1] == '*'
                {
                    depth += 1;
                    index += 2;
                    continue;
                }
                if characters[index] == '*' && characters[index + 1] == '/' {
                    depth -= 1;
                    index += 2;
                    if depth == 0 {
                        return Some(index);
                    }
                    continue;
                }
                index += 1;
            }
            Some(characters.len())
        }
        _ => None,
    }
}

fn rust_lifetime_start(characters: &[char], start: usize) -> bool {
    if characters.get(start) != Some(&'\'') {
        return false;
    }
    let Some(first) = characters.get(start + 1) else {
        return false;
    };
    if !first.is_alphabetic() && *first != '_' {
        return false;
    }
    let mut end = start + 2;
    while characters
        .get(end)
        .is_some_and(|character| character.is_alphanumeric() || *character == '_')
    {
        end += 1;
    }
    characters.get(end) != Some(&'\'')
}

fn js_regex_signature_end(characters: &[char], start: usize) -> Option<usize> {
    if characters.get(start) != Some(&'/') || matches!(characters.get(start + 1), Some('/' | '*')) {
        return None;
    }
    let mut index = start + 1;
    let mut in_class = false;
    while index < characters.len() {
        match characters[index] {
            '\\' => index = index.saturating_add(2),
            '[' => {
                in_class = true;
                index += 1;
            }
            ']' => {
                in_class = false;
                index += 1;
            }
            '/' if !in_class => {
                index += 1;
                while characters
                    .get(index)
                    .is_some_and(|character| character.is_alphabetic())
                {
                    index += 1;
                }
                return Some(index);
            }
            _ => index += 1,
        }
    }
    Some(characters.len())
}

fn previous_non_whitespace(characters: &[char], index: usize) -> Option<usize> {
    (0..index)
        .rev()
        .find(|candidate| !characters[*candidate].is_whitespace())
}

fn next_non_whitespace(characters: &[char], index: usize) -> Option<usize> {
    (index + 1..characters.len()).find(|candidate| !characters[*candidate].is_whitespace())
}

fn generic_angle_has_close(characters: &[char], start: usize) -> bool {
    let (mut angles, mut parentheses, mut brackets, mut braces) = (1usize, 0usize, 0usize, 0usize);
    let mut index = start + 1;
    while index < characters.len() {
        if let Some(end) = raw_signature_end(characters, index, SignatureDialect::default()) {
            index = end;
            continue;
        }
        if let Some(end) = template_signature_end(characters, index) {
            index = end;
            continue;
        }
        if let Some(end) = comment_signature_end(characters, index, SignatureDialect::default()) {
            index = end;
            continue;
        }
        if matches!(characters[index], '\'' | '"') {
            index = quoted_signature_end(characters, index, SignatureDialect::default());
            continue;
        }
        match characters[index] {
            '(' => parentheses += 1,
            ')' if parentheses == 0 && brackets == 0 && braces == 0 => return false,
            ')' => parentheses = parentheses.saturating_sub(1),
            '[' => brackets += 1,
            ']' if brackets == 0 && parentheses == 0 && braces == 0 => return false,
            ']' => brackets = brackets.saturating_sub(1),
            '{' => braces += 1,
            '}' if braces == 0 && parentheses == 0 && brackets == 0 => return false,
            '}' => braces = braces.saturating_sub(1),
            '<' if !matches!(characters.get(index + 1), Some('<' | '=')) => angles += 1,
            '>' if !matches!(characters.get(index + 1), Some('=')) => {
                angles -= 1;
                if angles == 0 {
                    return true;
                }
            }
            ';' if parentheses == 0 && brackets == 0 && braces == 0 => return false,
            _ => {}
        }
        index += 1;
    }
    false
}

fn generic_angle_open(characters: &[char], index: usize) -> bool {
    if characters.get(index) != Some(&'<') || matches!(characters.get(index + 1), Some('<' | '=')) {
        return false;
    }
    let Some(previous) = previous_non_whitespace(characters, index) else {
        return false;
    };
    let Some(next) = next_non_whitespace(characters, index) else {
        return false;
    };
    if !matches!(characters[previous], '>' | ':' | ')' | ']')
        && !characters[previous].is_alphanumeric()
        && characters[previous] != '_'
    {
        return false;
    }
    !matches!(
        characters[next],
        '<' | '=' | '>' | ',' | ';' | ')' | ']' | '}'
    ) && generic_angle_has_close(characters, index)
}

fn cpp_operator_equals(characters: &[char], index: usize) -> bool {
    let mut cursor = index;
    while cursor > 0 && characters[cursor - 1].is_whitespace() {
        cursor -= 1;
    }
    while cursor > 0
        && matches!(
            characters[cursor - 1],
            '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '!' | '<' | '>' | '~'
        )
    {
        cursor -= 1;
    }
    while cursor > 0 && characters[cursor - 1].is_whitespace() {
        cursor -= 1;
    }
    let end = cursor;
    while cursor > 0 && (characters[cursor - 1].is_alphanumeric() || characters[cursor - 1] == '_')
    {
        cursor -= 1;
    }
    characters[cursor..end].iter().collect::<String>() == "operator"
}

fn standalone_default_equals(characters: &[char], index: usize, dialect: SignatureDialect) -> bool {
    if characters.get(index) != Some(&'=') {
        return false;
    }
    if dialect.cpp_operators && cpp_operator_equals(characters, index) {
        return false;
    }
    let previous =
        previous_non_whitespace(characters, index).and_then(|value| characters.get(value));
    let next = characters.get(index + 1);
    !previous.is_some_and(|value| {
        matches!(
            value,
            '=' | '!' | '<' | '>' | '-' | ':' | '+' | '*' | '/' | '%' | '&' | '|' | '^'
        )
    }) && !next.is_some_and(|value| matches!(value, '=' | '>'))
}

fn skip_signature_default(
    characters: &[char],
    start: usize,
    base_depth: (usize, usize, usize, usize),
    dialect: SignatureDialect,
) -> usize {
    let (mut parentheses, mut brackets, mut braces, mut angles) = base_depth;
    let mut index = start;
    let mut regex_allowed = true;
    let mut python_lambda_parameters = 0usize;
    while index < characters.len() {
        if dialect.php_heredoc {
            if let Some(end) = php_heredoc_signature_end(characters, index) {
                index = end;
                regex_allowed = false;
                continue;
            }
        }
        if let Some(end) = raw_signature_end(characters, index, dialect) {
            index = end;
            regex_allowed = false;
            continue;
        }
        if let Some(end) = template_signature_end(characters, index) {
            index = end;
            regex_allowed = false;
            continue;
        }
        if let Some(end) = comment_signature_end(characters, index, dialect) {
            index = end;
            continue;
        }
        if !dialect.python_syntax
            && characters[index] == '\''
            && rust_lifetime_start(characters, index)
        {
            index += 1;
            regex_allowed = false;
            continue;
        }
        if matches!(characters[index], '\'' | '"') {
            index = quoted_signature_end(characters, index, dialect);
            regex_allowed = false;
            continue;
        }
        if dialect.javascript_regex && characters[index] == '/' && regex_allowed {
            if let Some(end) = js_regex_signature_end(characters, index) {
                index = end;
                regex_allowed = false;
                continue;
            }
        }
        if dialect.python_syntax
            && (parentheses, brackets, braces, angles) == base_depth
            && characters[index..].starts_with(&['l', 'a', 'm', 'b', 'd', 'a'])
            && (index == 0
                || !characters[index - 1].is_alphanumeric() && characters[index - 1] != '_')
            && characters
                .get(index + 6)
                .is_none_or(|character| !character.is_alphanumeric() && *character != '_')
        {
            python_lambda_parameters += 1;
            index += 6;
            regex_allowed = false;
            continue;
        }
        match characters[index] {
            '(' => {
                parentheses += 1;
                regex_allowed = true;
            }
            ')' if parentheses == base_depth.0 => return index,
            ')' => {
                parentheses = parentheses.saturating_sub(1);
                regex_allowed = false;
            }
            '[' => {
                brackets += 1;
                regex_allowed = true;
            }
            ']' if brackets == base_depth.1 => return index,
            ']' => {
                brackets = brackets.saturating_sub(1);
                regex_allowed = false;
            }
            '{' => {
                braces += 1;
                regex_allowed = true;
            }
            '}' if braces == base_depth.2 => return index,
            '}' => {
                braces = braces.saturating_sub(1);
                regex_allowed = false;
            }
            '<' if generic_angle_open(characters, index) => {
                angles += 1;
                regex_allowed = true;
            }
            '>' if angles > base_depth.3 => {
                angles -= 1;
                regex_allowed = false;
            }
            ':' if dialect.python_syntax
                && python_lambda_parameters > 0
                && (parentheses, brackets, braces, angles) == base_depth =>
            {
                python_lambda_parameters -= 1;
                regex_allowed = true;
            }
            ',' if dialect.python_syntax
                && python_lambda_parameters > 0
                && (parentheses, brackets, braces, angles) == base_depth =>
            {
                regex_allowed = true;
            }
            ',' | ';' if (parentheses, brackets, braces, angles) == base_depth => {
                return index + usize::from(characters[index] == ',');
            }
            character if character.is_whitespace() => {}
            '=' | ':' | '?' | '!' | '&' | '|' | '+' | '-' | '*' | '/' | '%' | '^' | '~' => {
                regex_allowed = true;
            }
            _ => regex_allowed = false,
        }
        index += 1;
    }
    index
}

fn redact_signature(value: &str, dialect: SignatureDialect) -> Option<String> {
    if value.len() > CONCEPT_SIGNATURE_SCAN_MAX_BYTES {
        return None;
    }
    let characters = value.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(value.len().min(CONCEPT_SIGNATURE_MAX_BYTES));
    let (mut parentheses, mut brackets, mut braces, mut angles) = (0, 0, 0, 0);
    let mut index = 0usize;
    let mut regex_allowed = true;
    while index < characters.len() {
        if characters[index].is_control() {
            if matches!(characters[index], '\r' | '\n' | '\t') {
                output.push(' ');
                index += 1;
                continue;
            }
            return None;
        }
        if dialect.php_heredoc {
            if let Some(end) = php_heredoc_signature_end(&characters, index) {
                output.push(' ');
                index = end;
                regex_allowed = false;
                continue;
            }
        }
        if let Some(end) = raw_signature_end(&characters, index, dialect) {
            output.push(' ');
            index = end;
            regex_allowed = false;
            continue;
        }
        if let Some(end) = template_signature_end(&characters, index) {
            output.push(' ');
            index = end;
            regex_allowed = false;
            continue;
        }
        if let Some(end) = comment_signature_end(&characters, index, dialect) {
            output.push(' ');
            index = end;
            continue;
        }
        if !dialect.python_syntax
            && characters[index] == '\''
            && rust_lifetime_start(&characters, index)
        {
            output.push(characters[index]);
            index += 1;
            regex_allowed = false;
            continue;
        }
        if matches!(characters[index], '\'' | '"') {
            output.push(' ');
            index = quoted_signature_end(&characters, index, dialect);
            regex_allowed = false;
            continue;
        }
        if dialect.javascript_regex && characters[index] == '/' && regex_allowed {
            if let Some(end) = js_regex_signature_end(&characters, index) {
                output.push(' ');
                index = end;
                regex_allowed = false;
                continue;
            }
        }
        if standalone_default_equals(&characters, index, dialect) {
            output.push(' ');
            index = skip_signature_default(
                &characters,
                index + 1,
                (parentheses, brackets, braces, angles),
                dialect,
            );
            regex_allowed = true;
            continue;
        }
        let numeric_boundary =
            index == 0 || !characters[index - 1].is_alphanumeric() && characters[index - 1] != '_';
        if characters[index].is_ascii_digit() && numeric_boundary {
            output.push(' ');
            index += 1;
            while index < characters.len()
                && (characters[index].is_alphanumeric()
                    || matches!(characters[index], '_' | '.' | '+' | '-'))
            {
                index += 1;
            }
            regex_allowed = false;
            continue;
        }
        match characters[index] {
            '(' => {
                parentheses += 1;
                regex_allowed = true;
            }
            ')' => {
                parentheses = parentheses.saturating_sub(1);
                regex_allowed = false;
            }
            '[' => {
                brackets += 1;
                regex_allowed = true;
            }
            ']' => {
                brackets = brackets.saturating_sub(1);
                regex_allowed = false;
            }
            '{' => {
                braces += 1;
                regex_allowed = true;
            }
            '}' => {
                braces = braces.saturating_sub(1);
                regex_allowed = false;
            }
            '<' if generic_angle_open(&characters, index) => {
                angles += 1;
                regex_allowed = true;
            }
            '>' => {
                angles = angles.saturating_sub(1);
                regex_allowed = false;
            }
            character if character.is_whitespace() => {}
            '=' | ':' | '?' | '!' | '&' | '|' | '+' | '-' | '*' | '/' | '%' | '^' | '~' | ',' => {
                regex_allowed = true;
            }
            _ => regex_allowed = false,
        }
        output.push(characters[index]);
        index += 1;
    }
    Some(output)
}

fn bounded_concept_field_with_status(
    value: &str,
    byte_limit: usize,
) -> Option<NormalizedConceptDocumentation> {
    let terms = concept_index_terms(value)?;
    let mut output = String::new();
    let mut truncated = terms.len() > CONCEPT_INDEX_TERM_LIMIT;
    for term in terms.into_iter().take(CONCEPT_INDEX_TERM_LIMIT) {
        if term.len() > CONCEPT_TERM_MAX_BYTES {
            truncated = true;
            continue;
        }
        let separator = usize::from(!output.is_empty());
        if output
            .len()
            .saturating_add(separator)
            .saturating_add(term.len())
            > byte_limit
        {
            truncated = true;
            break;
        }
        if separator == 1 {
            output.push(' ');
        }
        output.push_str(&term);
    }
    Some(NormalizedConceptDocumentation {
        value: output,
        truncated,
    })
}

fn bounded_concept_field(value: &str, byte_limit: usize) -> Option<String> {
    bounded_concept_field_with_status(value, byte_limit).map(|field| field.value)
}

pub(crate) fn normalize_concept_documentation(
    value: &str,
) -> Option<NormalizedConceptDocumentation> {
    bounded_concept_field_with_status(value, CONCEPT_FIELD_MAX_BYTES)
}

fn concept_document(
    name: &str,
    path: &str,
    signature: Option<&str>,
    documentation_search: &str,
) -> ConceptDocument {
    let name_search = bounded_concept_field(name, CONCEPT_FIELD_MAX_BYTES).unwrap_or_default();
    let path_search = bounded_concept_field(path, CONCEPT_FIELD_MAX_BYTES).unwrap_or_default();
    let signature_search = signature
        .and_then(|value| redact_signature(value, signature_dialect(path)))
        .and_then(|value| bounded_concept_field(&value, CONCEPT_SIGNATURE_MAX_BYTES))
        .unwrap_or_default();
    ConceptDocument {
        name_search,
        path_search,
        path_sort: concept_path_sort(path),
        signature_search,
        documentation_search: documentation_search.to_string(),
    }
}

fn insert_concept_document(
    connection: &Connection,
    symbol_id: i64,
    name: &str,
    path: &str,
    signature: Option<&str>,
    documentation_search: &str,
) -> SqlResult<()> {
    let document = concept_document(name, path, signature, documentation_search);
    connection.execute(
        "INSERT INTO symbol_concepts(
             symbol_id, name_search, path_search, path_sort, signature_search,
             documentation_search
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            symbol_id,
            document.name_search,
            document.path_search,
            document.path_sort,
            document.signature_search,
            document.documentation_search
        ],
    )?;
    Ok(())
}

pub(crate) fn concept_documentation_language_supported(language: &str) -> bool {
    matches!(
        language,
        "javascript" | "python" | "rust" | "tsx" | "typescript"
    )
}

fn valid_documentation_search(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= CONCEPT_FIELD_MAX_BYTES
        && value.split(' ').all(|term| {
            !term.is_empty()
                && term.len() <= CONCEPT_TERM_MAX_BYTES
                && term.chars().all(concept_term_char)
        })
}

fn concept_documentation_stats_on(connection: &Connection) -> SqlResult<ConceptDocumentationStats> {
    connection.query_row(
        "SELECT
             COALESCE(SUM(indexed_documents), 0),
             COALESCE(SUM(secret_omitted), 0),
             COALESCE(SUM(size_omitted), 0),
             COALESCE(SUM(CASE WHEN language_supported = 0 THEN 1 ELSE 0 END), 0)
         FROM concept_documentation_file_stats",
        [],
        |row| {
            let bounded = |value: i64| u32::try_from(value).unwrap_or(u32::MAX);
            Ok(ConceptDocumentationStats {
                indexed_documents: bounded(row.get(0)?),
                secret_omitted: bounded(row.get(1)?),
                size_omitted: bounded(row.get(2)?),
                unsupported_language_files: bounded(row.get(3)?),
            })
        },
    )
}

/// The source state a complete index was built from: a commit, plus the
/// indexable paths whose rows can differ from it. Every other indexable path
/// in the index matches its blob in that commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedCommit {
    pub commit: String,
    pub changed_paths: BTreeSet<String>,
}

pub(crate) fn meta_value_on(connection: &Connection, key: &str) -> SqlResult<Option<String>> {
    connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
}

/// The recorded commit with the fingerprint stored for its rows, read as it
/// is. [`indexed_commit_checked_on`] also checks the rows.
struct RecordedCommit {
    bound: IndexedCommit,
    fingerprint: [u8; 32],
}

fn recorded_commit_on(connection: &Connection) -> SqlResult<Option<RecordedCommit>> {
    let Some(commit) = meta_value_on(connection, INDEXED_COMMIT_META_KEY)? else {
        return Ok(None);
    };
    let Some(paths) = meta_value_on(connection, INDEXED_CHANGED_PATHS_META_KEY)? else {
        return Ok(None);
    };
    let Some(fingerprint) = meta_value_on(connection, INDEXED_ROWS_FINGERPRINT_META_KEY)? else {
        return Ok(None);
    };
    if !crate::git::is_full_git_oid(&commit) {
        return Ok(None);
    }
    let Some(fingerprint) = fingerprint_from_hex(&fingerprint) else {
        return Ok(None);
    };
    let Ok(changed_paths) = serde_json::from_str::<BTreeSet<String>>(&paths) else {
        return Ok(None);
    };
    if changed_paths.len() > INDEXED_CHANGED_PATH_LIMIT {
        return Ok(None);
    }
    Ok(Some(RecordedCommit {
        bound: IndexedCommit {
            commit,
            changed_paths,
        },
        fingerprint,
    }))
}

fn indexed_commit_checked_on(connection: &Connection) -> SqlResult<Option<IndexedCommit>> {
    let Some(recorded) = recorded_commit_on(connection)? else {
        return Ok(None);
    };
    if rows_fingerprint_on(connection, &recorded.bound.changed_paths)? != recorded.fingerprint {
        return Ok(None);
    }
    Ok(Some(recorded.bound))
}

fn file_row_digest(path: &str, content_sha256: Option<&str>) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(path.as_bytes());
    digest.update([0]);
    digest.update(content_sha256.unwrap_or("").as_bytes());
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest.finalize());
    bytes
}

fn fingerprint_from_hex(value: &str) -> Option<[u8; 32]> {
    if !crate::hex::is_lower(value, 64) {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (byte, pair) in bytes.iter_mut().zip(value.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(bytes)
}

fn xor_into(target: &mut [u8; 32], value: &[u8; 32]) {
    for (byte, other) in target.iter_mut().zip(value) {
        *byte ^= other;
    }
}

fn rows_fingerprint_on(
    connection: &Connection,
    excluded: &BTreeSet<String>,
) -> SqlResult<[u8; 32]> {
    let mut statement = connection.prepare_cached("SELECT path, content_sha256 FROM files")?;
    let mut rows = statement.query([])?;
    let mut fingerprint = [0u8; 32];
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        if excluded.contains(&path) {
            continue;
        }
        let content: Option<String> = row.get(1)?;
        xor_into(
            &mut fingerprint,
            &file_row_digest(&path, content.as_deref()),
        );
    }
    Ok(fingerprint)
}

fn write_recorded_commit_on(connection: &Connection, recorded: &RecordedCommit) -> SqlResult<()> {
    if recorded.bound.changed_paths.len() > INDEXED_CHANGED_PATH_LIMIT {
        return clear_indexed_commit_on(connection);
    }
    let paths = serde_json::to_string(&recorded.bound.changed_paths)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    set_meta_on(connection, INDEXED_COMMIT_META_KEY, &recorded.bound.commit)?;
    set_meta_on(connection, INDEXED_CHANGED_PATHS_META_KEY, &paths)?;
    set_meta_on(
        connection,
        INDEXED_ROWS_FINGERPRINT_META_KEY,
        &crate::hex::encode(&recorded.fingerprint),
    )
}

fn clear_indexed_commit_on(connection: &Connection) -> SqlResult<()> {
    connection.execute(
        "DELETE FROM meta WHERE key IN (?1, ?2, ?3)",
        params![
            INDEXED_COMMIT_META_KEY,
            INDEXED_CHANGED_PATHS_META_KEY,
            INDEXED_ROWS_FINGERPRINT_META_KEY
        ],
    )?;
    Ok(())
}

/// A file row about to be written outside a complete index may stop matching
/// the recorded commit, so its path joins the list `impact` compares and its
/// current row leaves the fingerprint. Call it before the row changes, in the
/// same transaction. A complete index clears the commit before its first
/// write, so its own writes skip this.
fn note_file_row_write_on(connection: &Connection, path: &str) -> SqlResult<()> {
    let Some(mut recorded) = recorded_commit_on(connection)? else {
        return Ok(());
    };
    if !recorded.bound.changed_paths.insert(path.to_string()) {
        return Ok(());
    }
    let current: Option<Option<String>> = connection
        .query_row(
            "SELECT content_sha256 FROM files WHERE path = ?1",
            params![path],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(content) = current {
        xor_into(
            &mut recorded.fingerprint,
            &file_row_digest(path, content.as_deref()),
        );
    }
    write_recorded_commit_on(connection, &recorded)
}

pub(crate) fn set_meta_on(connection: &Connection, key: &str, value: &str) -> SqlResult<()> {
    connection.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn update_concept_documentation_meta_on(connection: &Connection) -> SqlResult<()> {
    let stats = concept_documentation_stats_on(connection)?;
    for (key, value) in [
        (
            CONCEPT_DOCUMENTATION_LANGUAGES_META_KEY,
            CONCEPT_DOCUMENTATION_SUPPORTED_LANGUAGES.to_string(),
        ),
        (
            CONCEPT_DOCUMENTATION_INDEXED_META_KEY,
            stats.indexed_documents.to_string(),
        ),
        (
            CONCEPT_DOCUMENTATION_SECRET_OMITTED_META_KEY,
            stats.secret_omitted.to_string(),
        ),
        (
            CONCEPT_DOCUMENTATION_SIZE_OMITTED_META_KEY,
            stats.size_omitted.to_string(),
        ),
        (
            CONCEPT_DOCUMENTATION_UNSUPPORTED_META_KEY,
            stats.unsupported_language_files.to_string(),
        ),
    ] {
        set_meta_on(connection, key, &value)?;
    }
    Ok(())
}

fn highlighted_fts_terms(values: [&str; 2]) -> Vec<String> {
    const START: char = '\u{001e}';
    const END: char = '\u{001f}';
    const LIMIT: usize = 32;

    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    for value in values {
        let mut remaining = value;
        while let Some(start) = remaining.find(START) {
            remaining = &remaining[start + START.len_utf8()..];
            let Some(end) = remaining.find(END) else {
                break;
            };
            let term = remaining[..end].trim();
            let is_token = !term.is_empty()
                && term.len() <= 512
                && term
                    .chars()
                    .all(|character| character.is_alphanumeric() || character == '_');
            if is_token && seen.insert(term.to_lowercase()) {
                terms.push(term.to_string());
                if terms.len() == LIMIT {
                    return terms;
                }
            }
            remaining = &remaining[end + END.len_utf8()..];
        }
    }
    terms
}

/// Per-file batch ready to be committed in a single transaction.
/// Symbols hold local indices; the store resolves them to rowids at commit time.
#[derive(Debug, Default)]
pub struct PendingFile {
    pub path: String,
    pub mtime: i64,
    pub content_sha256: String,
    /// Language id — `python`, `typescript`, `tsx`, `javascript`, `rust`.
    /// Stored on every symbol of this file; powers the `language` query filter
    /// (defends against cross-language name collisions in monorepos).
    pub language: String,
    pub symbols: Vec<PendingSymbol>,
    pub edges: Vec<PendingEdge>,
}

/// A C/C++ enum row, keyed by its name and the names of its parents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CppEnumRow {
    pub file_path: String,
    pub key: String,
    pub signature: Option<String>,
}

#[derive(Debug)]
pub struct PendingSymbol {
    pub name: String,
    pub kind: String,
    pub line_start: u32,
    pub line_end: u32,
    pub signature: Option<String>,
    /// Index into `symbols` vec of the parent (e.g. class for a method). None = top-level.
    pub parent_index: Option<usize>,
    /// Decorator/attribute names, comma-delimited with leading+trailing commas
    /// for safe `LIKE ',name,'` matching. e.g. `,pytest.fixture,property,`,
    /// `,tokio::main,`, or None.
    pub decorators: Option<String>,
}

#[derive(Debug)]
pub struct PendingEdge {
    /// Index into `symbols` vec of the symbol making the call/import.
    pub from_index: usize,
    /// Leaf name — `foo` in `obj.foo()`, `baz` in `from a.b import baz`.
    pub to_name: String,
    /// Fully-qualified path as in source — `obj.foo`, `a.b.baz`, `Foo::bar`.
    /// None if no resolvable path beyond the leaf.
    pub to_path: Option<String>,
    /// Type/namespace prefix — `SessionStore` for `SessionStore::new()`, `Foo`
    /// for `Foo::bar()`. None if no prefix (free function, plain method on a
    /// variable). Lets `mmcg_callers <Type>` find Rust constructor and
    /// associated-function calls that would otherwise hide under their leaf name.
    pub to_type: Option<String>,
    /// Syntactic target constraint: function, method, scoped, macro, or indirect.
    /// This rules out incompatible definitions without claiming type resolution.
    pub target_kind: Option<String>,
    pub kind: String,
    pub line: u32,
}

#[derive(Debug)]
pub(crate) struct CallWitness {
    pub line: u32,
    pub to_path: Option<String>,
    pub to_type: Option<String>,
    pub target_kind: Option<String>,
    pub match_basis: &'static str,
}

pub(crate) enum CallCandidateEvidence {
    Unique(CallWitness),
    Missing,
    Unresolved(&'static str),
}

/// Private snapshot directories of live stores. `process::exit` runs no
/// destructors, so an exiting process removes them through
/// [`remove_snapshot_directories`].
static SNAPSHOT_DIRECTORIES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

struct SnapshotDirectory(tempfile::TempDir);

impl SnapshotDirectory {
    fn new(directory: tempfile::TempDir) -> Self {
        SNAPSHOT_DIRECTORIES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(directory.path().to_path_buf());
        Self(directory)
    }
}

impl Drop for SnapshotDirectory {
    fn drop(&mut self) {
        SNAPSHOT_DIRECTORIES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|path| path != self.0.path());
    }
}

/// Remove every live snapshot directory. Only for a process about to exit:
/// stores that still use one fail afterwards. Windows refuses to delete a
/// file that SQLite still holds open, so there a snapshot in use stays behind
/// and the failure is printed.
pub(crate) fn remove_snapshot_directories() {
    for path in SNAPSHOT_DIRECTORIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain(..)
    {
        if let Err(error) = std::fs::remove_dir_all(&path) {
            eprintln!(
                "[mmcg] could not remove index snapshot {}: {error}",
                path.display()
            );
        }
    }
}

pub struct Store {
    conn: Connection,
    _snapshot_dir: Option<SnapshotDirectory>,
    db_path: PathBuf,
    source_snapshot_state: Option<IndexFileState>,
    guard_stack: RefCell<Vec<GuardFrame>>,
    /// Top of `guard_stack`, published for the progress handlers. They are
    /// installed once per connection and cannot borrow the stack itself.
    active_frame: Arc<Mutex<Option<GuardFrame>>>,
    ops_counter: Arc<AtomicU64>,
    interrupt_source: Arc<AtomicU8>,
    default_budget: Cell<WorkBudget>,
    managed_root: Option<PathBuf>,
    serve_root: Option<PathBuf>,
    /// Set when `serve` declines to use this folder's index. The server
    /// still starts, but it does not create or open `.mastermind/mmcg.db`.
    not_a_repository: bool,
    serve_refusal: Option<ServeRefusal>,
    source_read_receipts: crate::source_read::Receipts,
    pub(crate) rust_cli_cache: crate::queries::RustCliCache,
    /// Files re-indexed by the current request because the index came from an
    /// older extractor contract. The MCP layer reports it with the answer.
    extractor_rebuild: Cell<Option<u32>>,
}

#[derive(Debug, PartialEq, Eq)]
struct SourceFileState {
    len: u64,
    identity: crate::bounded_fs::StableFileIdentity,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct IndexFileState {
    database: SourceFileState,
    wal: Option<SourceFileState>,
}

#[derive(Debug, Clone, Copy)]
struct SnapshotCopyBudget {
    max_bytes: u64,
    deadline: Instant,
}

impl SnapshotCopyBudget {
    fn for_request(request_deadline: Option<Instant>) -> Self {
        let hard_deadline = Instant::now() + READ_ONLY_SNAPSHOT_TIMEOUT;
        Self {
            max_bytes: READ_ONLY_SNAPSHOT_MAX_BYTES,
            deadline: request_deadline.map_or(hard_deadline, |value| value.min(hard_deadline)),
        }
    }
}

fn sqlite_io_error(context: &str, error: std::io::Error) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        Some(format!("{context}: {error}")),
    )
}

/// Settings for a WAL-mode connection that writes the index.
const WRITER_PRAGMAS: &str = "PRAGMA foreign_keys = ON;
    PRAGMA journal_mode = WAL;
    PRAGMA synchronous = NORMAL;
    PRAGMA busy_timeout = 5000;
    PRAGMA cache_size = -65536;";

fn sqlite_snapshot_changed() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some("index changed while creating a read-only snapshot".into()),
    )
}

fn sqlite_snapshot_too_large() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
        Some("active index snapshot exceeds the read-only copy limit".into()),
    )
}

fn sqlite_snapshot_timeout() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
        Some("active index snapshot exceeded its copy deadline".into()),
    )
}

#[cfg(unix)]
fn verify_sqlite_main_file_identity(
    connection: &Connection,
    _expected: crate::bounded_fs::StableFileIdentity,
) -> SqlResult<()> {
    let mut moved = 0_i32;
    let result = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_HAS_MOVED,
            std::ptr::addr_of_mut!(moved).cast(),
        )
    };
    if result == rusqlite::ffi::SQLITE_OK && moved == 0 {
        Ok(())
    } else if result == rusqlite::ffi::SQLITE_OK {
        Err(sqlite_snapshot_changed())
    } else {
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(result),
            Some("cannot verify the SQLite database handle".into()),
        ))
    }
}

#[cfg(windows)]
fn verify_sqlite_main_file_identity(
    connection: &Connection,
    expected: crate::bounded_fs::StableFileIdentity,
) -> SqlResult<()> {
    let mut handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
    let result = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_WIN32_GET_HANDLE,
            std::ptr::addr_of_mut!(handle).cast(),
        )
    };
    if result != rusqlite::ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(result),
            Some("cannot inspect the SQLite database handle".into()),
        ));
    }
    let actual = crate::bounded_fs::stable_windows_handle_identity(handle)
        .map_err(|error| sqlite_io_error("inspect SQLite database handle", error))?;
    if actual.same_object(expected) {
        Ok(())
    } else {
        Err(sqlite_snapshot_changed())
    }
}

#[cfg(not(any(unix, windows)))]
fn verify_sqlite_main_file_identity(
    _connection: &Connection,
    _expected: crate::bounded_fs::StableFileIdentity,
) -> SqlResult<()> {
    Err(sqlite_io_error(
        "inspect SQLite database handle",
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "SQLite handle identity is unavailable on this platform",
        ),
    ))
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut value = db_path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn validate_writable_sidecars(
    root: &crate::bounded_fs::RootCapability,
    db_path: &Path,
) -> SqlResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(db_path, suffix);
        match crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(
            root,
            &sidecar,
            crate::bounded_fs::ReadControl::default(),
        ) {
            Ok(_) => {}
            Err(error) => {
                return Err(sqlite_bounded_error(
                    "inspect writable index sidecar",
                    error,
                ));
            }
        }
    }
    root.verify()
        .map_err(|error| sqlite_bounded_error("verify writable index sidecars", error))
}

fn normalized_schema_sql(value: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Quote {
        Single,
        Double,
        Backtick,
        Bracket,
    }

    let characters = value.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(value.len());
    let mut quote = None;
    let mut index = 0usize;
    while index < characters.len() {
        let character = characters[index];
        if let Some(active) = quote {
            output.push(character);
            let closing = match active {
                Quote::Single => '\'',
                Quote::Double => '"',
                Quote::Backtick => '`',
                Quote::Bracket => ']',
            };
            if character == closing {
                if characters.get(index + 1) == Some(&closing) {
                    output.push(closing);
                    index += 2;
                    continue;
                }
                quote = None;
            }
            index += 1;
            continue;
        }
        quote = match character {
            '\'' => Some(Quote::Single),
            '"' => Some(Quote::Double),
            '`' => Some(Quote::Backtick),
            '[' => Some(Quote::Bracket),
            _ => None,
        };
        if quote.is_some() {
            output.push(character);
        } else if !character.is_whitespace() {
            output.extend(character.to_lowercase());
        }
        index += 1;
    }
    output
}

fn concept_schema_contract() -> &'static [(&'static str, &'static str, String)] {
    CONCEPT_SCHEMA_CONTRACT.get_or_init(|| {
        let connection = Connection::open_in_memory()
            .expect("constant concept schema contract must open an in-memory database");
        connection
            .execute_batch(
                "CREATE TABLE symbols(id INTEGER PRIMARY KEY);
                 CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .expect("constant concept schema prerequisites must be valid");
        connection
            .execute_batch(CONCEPT_SCHEMA_DDL)
            .expect("constant concept schema DDL must be valid");
        CONCEPT_SCHEMA_OBJECTS
            .iter()
            .map(|&(object_type, name)| {
                let sql: String = connection
                    .query_row(
                        "SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2",
                        params![object_type, name],
                        |row| row.get(0),
                    )
                    .expect("constant concept schema object must exist");
                (object_type, name, normalized_schema_sql(&sql))
            })
            .collect()
    })
}

fn schema_object_sql(
    connection: &Connection,
    object_type: &str,
    name: &str,
) -> SqlResult<Option<String>> {
    connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2",
            params![object_type, name],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map(Option::flatten)
}

fn concept_schema_object_current_on(
    connection: &Connection,
    object_type: &str,
    name: &str,
) -> SqlResult<bool> {
    let Some((_, _, expected_sql)) =
        concept_schema_contract()
            .iter()
            .find(|(expected_type, expected_name, _)| {
                *expected_type == object_type && *expected_name == name
            })
    else {
        return Ok(false);
    };
    Ok(schema_object_sql(connection, object_type, name)?
        .is_some_and(|sql| normalized_schema_sql(&sql) == *expected_sql))
}

fn retire_schema_object_name(connection: &Connection, name: &str) -> SqlResult<()> {
    let mut statement = connection.prepare(
        "SELECT type FROM sqlite_master
         WHERE name = ?1 AND type IN ('trigger', 'index', 'view', 'table')
         ORDER BY CASE type
             WHEN 'trigger' THEN 1
             WHEN 'index' THEN 2
             WHEN 'view' THEN 3
             ELSE 4
         END",
    )?;
    let object_types = statement
        .query_map([name], |row| row.get::<_, String>(0))?
        .collect::<SqlResult<Vec<_>>>()?;
    drop(statement);
    let quoted_name = name.replace('"', "\"\"");
    for object_type in object_types {
        let keyword = match object_type.as_str() {
            "trigger" => "TRIGGER",
            "index" => "INDEX",
            "view" => "VIEW",
            "table" => "TABLE",
            _ => continue,
        };
        connection.execute_batch(&format!("DROP {keyword} IF EXISTS \"{quoted_name}\";"))?;
    }
    Ok(())
}

fn sqlite_bounded_error(
    context: &str,
    error: crate::bounded_fs::BoundedReadError,
) -> rusqlite::Error {
    match error {
        crate::bounded_fs::BoundedReadError::TooLarge { .. } => sqlite_snapshot_too_large(),
        crate::bounded_fs::BoundedReadError::SnapshotChanged => sqlite_snapshot_changed(),
        crate::bounded_fs::BoundedReadError::DeadlineExceeded
        | crate::bounded_fs::BoundedReadError::Interrupted => sqlite_snapshot_timeout(),
        crate::bounded_fs::BoundedReadError::Io(error) => sqlite_io_error(context, error),
        error => sqlite_io_error(
            context,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string()),
        ),
    }
}

fn source_file_state(
    root: &crate::bounded_fs::RootCapability,
    path: &Path,
    control: crate::bounded_fs::ReadControl<'_>,
) -> SqlResult<SourceFileState> {
    let identity = crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(
        root, path, control,
    )
    .map_err(|error| sqlite_bounded_error("read index", error))?
    .ok_or_else(|| {
        sqlite_io_error(
            "read index",
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("index `{}` does not exist", path.display()),
            ),
        )
    })?;
    Ok(SourceFileState {
        len: identity.length(),
        identity,
    })
}

fn optional_source_file_state(
    root: &crate::bounded_fs::RootCapability,
    path: &Path,
    control: crate::bounded_fs::ReadControl<'_>,
) -> SqlResult<Option<SourceFileState>> {
    crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(root, path, control)
        .map(|identity| {
            identity.map(|identity| SourceFileState {
                len: identity.length(),
                identity,
            })
        })
        .map_err(|error| sqlite_bounded_error("read index sidecar", error))
}

fn index_file_state(db_path: &Path) -> SqlResult<IndexFileState> {
    index_file_state_with_control(db_path, crate::bounded_fs::ReadControl::default())
}

fn index_file_state_with_control(
    db_path: &Path,
    control: crate::bounded_fs::ReadControl<'_>,
) -> SqlResult<IndexFileState> {
    let absolute = std::path::absolute(db_path)
        .map_err(|error| sqlite_io_error("resolve index path", error))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| rusqlite::Error::InvalidPath(absolute.clone()))?;
    let root = crate::bounded_fs::RootCapability::open(parent)
        .map_err(|error| sqlite_bounded_error("open index parent", error))?;
    Ok(IndexFileState {
        database: source_file_state(&root, &absolute, control)?,
        wal: optional_source_file_state(&root, &sqlite_sidecar_path(&absolute, "-wal"), control)?,
    })
}

fn copy_index_snapshot(
    db_path: &Path,
    budget: SnapshotCopyBudget,
) -> SqlResult<(tempfile::TempDir, Connection, IndexFileState)> {
    if Instant::now() >= budget.deadline {
        return Err(sqlite_snapshot_timeout());
    }
    let absolute = std::path::absolute(db_path)
        .map_err(|error| sqlite_io_error("resolve index path", error))?;
    let parent = absolute
        .parent()
        .ok_or_else(|| rusqlite::Error::InvalidPath(absolute.clone()))?;
    let root = crate::bounded_fs::RootCapability::open(parent)
        .map_err(|error| sqlite_bounded_error("open index parent", error))?;
    let control = crate::bounded_fs::ReadControl {
        deadline: Some(budget.deadline),
        interrupted: None,
    };
    let before = IndexFileState {
        database: source_file_state(&root, &absolute, control)?,
        wal: optional_source_file_state(&root, &sqlite_sidecar_path(&absolute, "-wal"), control)?,
    };
    validate_writable_sidecars(&root, &absolute)?;
    let expected_bytes = before
        .database
        .len
        .checked_add(before.wal.as_ref().map_or(0, |wal| wal.len))
        .ok_or_else(sqlite_snapshot_too_large)?;
    if expected_bytes > budget.max_bytes {
        return Err(sqlite_snapshot_too_large());
    }
    let snapshot_dir = tempfile::Builder::new()
        .prefix("mastermind-lens-index-")
        .tempdir()
        .map_err(|error| sqlite_io_error("create private index snapshot", error))?;
    let file_name = absolute
        .file_name()
        .ok_or_else(|| rusqlite::Error::InvalidPath(absolute.clone()))?;
    // Resolve only directory aliases. The final database component remains
    // protected by SQLite's NOFOLLOW open and the before/after identity checks.
    let sqlite_source_path = root.canonical_root().join(file_name);
    let snapshot_path = snapshot_dir
        .path()
        .canonicalize()
        .map_err(|error| sqlite_io_error("resolve private index snapshot", error))?
        .join(file_name);
    let (source_path, source_flags) = if before.wal.is_none() {
        (
            immutable_sqlite_uri(&sqlite_source_path)?,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    } else {
        (
            sqlite_source_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    };
    let source = Connection::open_with_flags(&source_path, source_flags)?;
    verify_sqlite_main_file_identity(&source, before.database.identity)?;
    let mut snapshot = Connection::open_with_flags(
        &snapshot_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    {
        let backup = rusqlite::backup::Backup::new(&source, &mut snapshot)?;
        loop {
            if Instant::now() >= budget.deadline {
                return Err(sqlite_snapshot_timeout());
            }
            match backup.step(128)? {
                rusqlite::backup::StepResult::Done => break,
                rusqlite::backup::StepResult::More => {}
                rusqlite::backup::StepResult::Busy | rusqlite::backup::StepResult::Locked => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => return Err(sqlite_snapshot_changed()),
            }
        }
    }
    snapshot.execute_batch("PRAGMA journal_mode = DELETE;")?;
    let snapshot_size = std::fs::symlink_metadata(&snapshot_path)
        .map_err(|error| sqlite_io_error("inspect private index snapshot", error))?
        .len();
    if snapshot_size > budget.max_bytes {
        return Err(sqlite_snapshot_too_large());
    }
    let after = IndexFileState {
        database: source_file_state(&root, &absolute, control)?,
        wal: optional_source_file_state(&root, &sqlite_sidecar_path(&absolute, "-wal"), control)?,
    };
    validate_writable_sidecars(&root, &absolute)?;
    verify_sqlite_main_file_identity(&source, before.database.identity)?;
    if after == before {
        return Ok((snapshot_dir, snapshot, before));
    }
    Err(sqlite_snapshot_changed())
}

fn open_private_index_snapshot(
    db_path: &Path,
    budget: SnapshotCopyBudget,
) -> SqlResult<(Connection, tempfile::TempDir, IndexFileState)> {
    let (snapshot_dir, connection, source_state) = copy_index_snapshot(db_path, budget)?;
    Ok((connection, snapshot_dir, source_state))
}

fn sqlite_vacuum_target(path: &Path) -> SqlResult<&str> {
    path.to_str()
        .ok_or_else(|| rusqlite::Error::InvalidPath(path.to_path_buf()))
}

fn encode_sqlite_uri_path(path: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = Vec::with_capacity(path.len());
    let mut previous_was_slash = false;
    for &byte in path {
        let byte = if cfg!(windows) && byte == b'\\' {
            b'/'
        } else {
            byte
        };
        if byte == b'/' {
            if !previous_was_slash {
                encoded.push(byte);
            }
            previous_was_slash = true;
            continue;
        }
        previous_was_slash = false;
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b':') {
            encoded.push(byte);
        } else {
            encoded.push(b'%');
            encoded.push(HEX[usize::from(byte >> 4)]);
            encoded.push(HEX[usize::from(byte & 0x0f)]);
        }
    }
    encoded
}

/// Environment variable that selects the index path, like `--index`. Both
/// skip the default-index Git and leftover checks.
pub const INDEX_PATH_ENV: &str = "MMCG_INDEX_PATH";

/// Long option that selects the index path, written `--index` on a command
/// line.
pub const INDEX_PATH_OPTION: &str = "index";

/// Why `serve` or the CLI declined a leftover or missing work tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeRefusal {
    /// Git ran and this folder is not a work tree.
    OutsideGitWorkTree,
    /// Git is missing, the work-tree probe timed out, or Git failed beside
    /// a `.git` entry.
    GitUnavailable,
    /// The leftover index holds data, or journal sidecars, and has no root.
    LeftoverUnrooted,
    /// The leftover index records another repository root.
    OtherRoot,
    /// The leftover index has no root and another schema version wrote it.
    /// `found` is its recorded schema version when that is a number.
    LeftoverOtherVersion { found: Option<u64> },
}

impl ServeRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::OutsideGitWorkTree => "not_a_repository",
            Self::GitUnavailable => "git_unavailable",
            Self::LeftoverUnrooted => "leftover_unrooted",
            Self::OtherRoot => "index_stale",
            Self::LeftoverOtherVersion { .. } => "schema_incompatible",
        }
    }

    pub fn guidance(self) -> String {
        let text = match self {
            Self::LeftoverOtherVersion { found } => {
                let found = found.map_or_else(
                    || "an unknown schema version".to_string(),
                    |found| format!("schema version {found}"),
                );
                return format!(
                    "leftover index has no root and was written with {found}, but this mastermind uses schema version {SCHEMA_VERSION}, so it is not claimed or migrated. The file is left as it is. Move it away, then run `mastermind index .`."
                );
            }
            Self::OutsideGitWorkTree => {
                "outside a Git work tree. Start from a repository, or pass --root PATH to one. A leftover .mastermind/mmcg.db in this folder is left as it is."
            }
            Self::GitUnavailable => {
                "git unavailable. The git command is missing, timed out, or failed on a repository it found. Install git, fix the repository, or retry when it can run."
            }
            Self::LeftoverUnrooted => {
                "leftover index has data but no root. The file is left as it is."
            }
            Self::OtherRoot => {
                "this folder's leftover index records another repository root, so it is not used. The file is left as it is."
            }
        };
        text.to_string()
    }

    pub fn cli_error(self) -> String {
        format!("{}: {}", self.code(), self.guidance())
    }
}

/// A leftover default index that must not be opened for answers or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexTrustIssue {
    LeftoverUnrooted,
    OtherRoot,
    LeftoverOtherVersion { found: Option<u64> },
}

impl IndexTrustIssue {
    pub fn serve_refusal(self) -> ServeRefusal {
        match self {
            Self::LeftoverUnrooted => ServeRefusal::LeftoverUnrooted,
            Self::OtherRoot => ServeRefusal::OtherRoot,
            Self::LeftoverOtherVersion { found } => ServeRefusal::LeftoverOtherVersion { found },
        }
    }

    pub fn cli_error(self) -> String {
        self.serve_refusal().cli_error()
    }
}

fn sqlite_readonly_uri(db_path: &Path, immutable: bool) -> SqlResult<PathBuf> {
    let query = if immutable {
        b"?mode=ro&immutable=1&cache=private".as_slice()
    } else {
        b"?mode=ro&cache=private".as_slice()
    };
    sqlite_file_uri(db_path, query)
}

fn immutable_sqlite_uri(db_path: &Path) -> SqlResult<PathBuf> {
    sqlite_readonly_uri(db_path, true)
}

#[cfg(unix)]
fn sqlite_file_uri(db_path: &Path, query: &[u8]) -> SqlResult<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let absolute = std::path::absolute(db_path)
        .map_err(|_| rusqlite::Error::InvalidPath(db_path.to_path_buf()))?;
    let mut uri = b"file:".to_vec();
    uri.extend(encode_sqlite_uri_path(absolute.as_os_str().as_bytes()));
    uri.extend_from_slice(query);
    Ok(PathBuf::from(OsString::from_vec(uri)))
}

#[cfg(not(unix))]
fn sqlite_file_uri(db_path: &Path, query: &[u8]) -> SqlResult<PathBuf> {
    let absolute = std::path::absolute(db_path)
        .map_err(|_| rusqlite::Error::InvalidPath(db_path.to_path_buf()))?;
    let text = absolute
        .to_str()
        .ok_or_else(|| rusqlite::Error::InvalidPath(absolute.clone()))?;
    let path = windows_sqlite_uri_path(text)
        .ok_or_else(|| rusqlite::Error::InvalidPath(absolute.clone()))?;
    let mut uri = b"file:".to_vec();
    uri.extend(path);
    uri.extend_from_slice(query);
    let uri = String::from_utf8(uri).map_err(|_| rusqlite::Error::InvalidPath(absolute))?;
    Ok(PathBuf::from(uri))
}

#[cfg(any(test, not(unix)))]
fn windows_sqlite_uri_path(text: &str) -> Option<Vec<u8>> {
    if text
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\?\UNC\"))
    {
        return None;
    }
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    if text.starts_with(r"\\") {
        return None;
    }
    let normalized = text.replace('\\', "/");
    let mut path = encode_sqlite_uri_path(normalized.as_bytes());
    if path.get(1) == Some(&b':') {
        path.insert(0, b'/');
    }
    Some(path)
}

fn connection_index_root(connection: &Connection) -> SqlResult<Option<String>> {
    let meta_exists = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !meta_exists {
        return Ok(None);
    }
    connection
        .query_row("SELECT value FROM meta WHERE key='index_root'", [], |row| {
            row.get(0)
        })
        .optional()
}

/// Open `.mastermind` when it is already a real directory. A missing
/// directory is `None`, so `serve` can skip creating it outside Git.
fn inspect_managed_index_directory(
    root: &crate::bounded_fs::RootCapability,
) -> SqlResult<Option<crate::bounded_fs::RootCapability>> {
    match crate::bounded_fs::inspect_path_kind_with_capability(
        root,
        Path::new(".mastermind"),
        crate::bounded_fs::ReadControl::default(),
    ) {
        Ok(crate::bounded_fs::BoundedPathKind::Directory) => {
            crate::bounded_fs::RootCapability::open(&root.canonical_root().join(".mastermind"))
                .map(Some)
                .map_err(|error| sqlite_bounded_error("open managed index directory", error))
        }
        Ok(_) => Err(sqlite_bounded_error(
            "open managed index directory",
            crate::bounded_fs::BoundedReadError::NotRegular,
        )),
        Err(crate::bounded_fs::BoundedReadError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(sqlite_bounded_error(
            "inspect managed index directory",
            error,
        )),
    }
}

/// Split SQL into identifier tokens so `CREATE VIRTUAL TABLE ... USING fts5`
/// can be recognised without matching table names.
fn sql_identifier_tokens(sql: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || c == '`' || c == '\'' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            let mut ident = String::new();
            for next in chars.by_ref() {
                if next == close {
                    break;
                }
                ident.push(next);
            }
            if !ident.is_empty() {
                tokens.push(ident.to_ascii_lowercase());
            }
        } else if c.is_ascii_alphanumeric() || c == '_' {
            let mut ident = String::new();
            ident.push(c);
            while let Some(next) = chars.peek().copied() {
                if next.is_ascii_alphanumeric() || next == '_' {
                    ident.push(chars.next().expect("peeked identifier character"));
                } else {
                    break;
                }
            }
            tokens.push(ident.to_ascii_lowercase());
        }
    }
    tokens
}

/// True when `sql` is a `CREATE VIRTUAL TABLE` statement that uses the FTS5
/// module. `fts5vocab` and ordinary tables are not included.
fn is_fts5_virtual_table_sql(sql: &str) -> bool {
    let tokens = sql_identifier_tokens(sql);
    if tokens.len() < 5 || tokens[0] != "create" || tokens[1] != "virtual" || tokens[2] != "table" {
        return false;
    }
    let mut rest = &tokens[3..];
    if rest.len() >= 3 && rest[0] == "if" && rest[1] == "not" && rest[2] == "exists" {
        rest = &rest[3..];
    }
    if rest.len() < 3 {
        return false;
    }
    // Skip the table name, and an optional schema qualifier.
    let rest = if rest.len() >= 4 && rest[1] == "using" {
        &rest[1..]
    } else if rest.len() >= 5 && rest[2] == "using" {
        &rest[2..]
    } else {
        return false;
    };
    rest[0] == "using" && rest[1] == "fts5"
}

fn fts5_virtual_table_names(connection: &Connection) -> SqlResult<Vec<String>> {
    let mut statement = connection
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table' AND sql IS NOT NULL")?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, sql)| is_fts5_virtual_table_sql(sql))
        .map(|(name, _)| name)
        .collect())
}

/// Shadow tables reported by SQLite itself, not by a name suffix list.
fn pragma_shadow_table_names(connection: &Connection) -> SqlResult<HashSet<String>> {
    let mut statement = match connection.prepare("PRAGMA table_list") {
        Ok(statement) => statement,
        Err(_) => return Ok(HashSet::new()),
    };
    let rows = statement
        .query_map([], |row| {
            let name: String = row.get(1)?;
            let kind: String = row.get(2)?;
            Ok((name, kind))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, kind)| kind.eq_ignore_ascii_case("shadow"))
        .map(|(name, _)| name)
        .collect())
}

fn table_exists(connection: &Connection, name: &str) -> SqlResult<bool> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(true),
        )
        .optional()
        .map(|row| row.unwrap_or(false))
}

/// Shadow tables of real FTS5 virtual tables. The name is derived from the
/// virtual table's name and must exist as a SQLite shadow table.
fn fts5_shadow_table_names(connection: &Connection) -> SqlResult<HashSet<String>> {
    let virtual_tables = fts5_virtual_table_names(connection)?;
    let reported = pragma_shadow_table_names(connection)?;
    let mut shadows = HashSet::new();
    for shadow in reported {
        let belongs = virtual_tables.iter().any(|virtual_table| {
            shadow.len() > virtual_table.len() + 1
                && shadow.starts_with(virtual_table)
                && shadow.as_bytes().get(virtual_table.len()) == Some(&b'_')
        });
        if belongs && table_exists(connection, &shadow)? {
            shadows.insert(shadow);
        }
    }
    Ok(shadows)
}

/// What an unrooted leftover holds, compared with a fresh index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftoverContent {
    /// The same schema as a fresh index, or part of it, and no project rows.
    Empty,
    /// Rows, or a schema object that differs from a fresh index.
    Data,
    /// Another schema version wrote it, so it cannot be compared. `found` is
    /// the recorded `schema_version` when it is a number.
    OtherVersion { found: Option<u64> },
}

/// The schema a fresh index has, read back from SQLite so it never drifts
/// from `init_schema`. Leftovers are compared to it structurally.
struct OfficialSchema {
    schema_version: Option<String>,
    pragmas: (i64, i64),
    used_bytes: i64,
    objects: HashMap<(String, String), String>,
}

/// Collapse whitespace outside quotes and lowercase everything outside
/// quotes, so two spellings of the same statement compare equal.
fn normalise_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut quote: Option<char> = None;
    let mut pending_space = false;
    for c in sql.chars() {
        if let Some(close) = quote {
            out.push(c);
            if c == close {
                quote = None;
            }
            continue;
        }
        if c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            let joins = out
                .chars()
                .last()
                .is_some_and(|last| last == '(' || last == ',')
                || c == ')'
                || c == ',';
            if !joins {
                out.push(' ');
            }
            pending_space = false;
        }
        match c {
            '\'' | '"' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '[' => {
                quote = Some(']');
                out.push(c);
            }
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// One line per row of a table-valued pragma, so a whole pragma compares as
/// text. Values keep their SQLite type.
fn pragma_rows(connection: &Connection, sql: &str, arguments: &[&str]) -> SqlResult<Vec<String>> {
    let mut statement = connection.prepare(sql)?;
    let columns = statement.column_count();
    let rows = statement
        .query_map(rusqlite::params_from_iter(arguments), |row| {
            let mut line = Vec::with_capacity(columns);
            for index in 0..columns {
                let value = match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Null => "null".to_string(),
                    rusqlite::types::ValueRef::Integer(value) => value.to_string(),
                    rusqlite::types::ValueRef::Real(value) => value.to_string(),
                    rusqlite::types::ValueRef::Text(value) => {
                        format!("'{}'", String::from_utf8_lossy(value))
                    }
                    rusqlite::types::ValueRef::Blob(value) => format!("x{}", value.len()),
                };
                line.push(value);
            }
            Ok(line.join("|"))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// A normalised description of one table: its kind, column count, `WITHOUT
/// ROWID` and `STRICT` flags, every column with its type, default, `NOT NULL`
/// and key position, every index with its columns, sort order and collation,
/// and every foreign key. Columns are sorted by name, because a column added
/// by `ALTER TABLE` lands at the end. A virtual table also keeps its
/// normalised `CREATE` statement, which holds the module arguments.
fn describe_table(connection: &Connection, name: &str, sql: &str) -> SqlResult<String> {
    let mut parts = pragma_rows(
        connection,
        "SELECT type, ncol, wr, strict FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
        &[name],
    )?;
    let mut columns = pragma_rows(
        connection,
        "SELECT name, upper(type), \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1)",
        &[name],
    )?;
    columns.sort();
    parts.extend(columns);
    let mut statement =
        connection.prepare("SELECT name FROM pragma_index_list(?1) ORDER BY name")?;
    let index_names = statement
        .query_map([name], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for index_name in index_names {
        parts.extend(pragma_rows(
            connection,
            "SELECT name, \"unique\", origin, partial FROM pragma_index_list(?1) WHERE name = ?2",
            &[name, &index_name],
        )?);
        parts.extend(pragma_rows(
            connection,
            "SELECT seqno, cid, name, \"desc\", coll, key FROM pragma_index_xinfo(?1)",
            &[&index_name],
        )?);
        let index_sql = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [&index_name],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        if let Some(index_sql) = index_sql {
            parts.push(normalise_sql(&index_sql));
        }
    }
    parts.extend(pragma_rows(
        connection,
        "SELECT id, seq, \"table\", \"from\", \"to\", on_update, on_delete, \"match\" FROM pragma_foreign_key_list(?1)",
        &[name],
    )?);
    // A virtual table keeps its module arguments only in its statement.
    if parts
        .first()
        .is_some_and(|kind| kind.starts_with("'virtual'|"))
    {
        parts.push(normalise_sql(sql));
    }
    Ok(parts.join(
        "
",
    ))
}

/// Every table, trigger and view in `main`, keyed by kind and name, with a
/// normalised description. Indexes are part of the table they belong to.
fn describe_schema(connection: &Connection) -> SqlResult<HashMap<(String, String), String>> {
    let mut statement = connection.prepare(
        "SELECT type, name, sql FROM sqlite_master WHERE type IN ('table', 'trigger', 'view') AND name NOT LIKE 'sqlite_%'",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut objects = HashMap::new();
    for (kind, name, sql) in rows {
        let description = if kind == "table" {
            describe_table(connection, &name, &sql)?
        } else {
            normalise_sql(&sql)
        };
        objects.insert((kind, name), description);
    }
    Ok(objects)
}

/// The `user_version` and `application_id` header fields, which a writer
/// uses to mark its file format.
fn version_pragmas(connection: &Connection) -> SqlResult<(i64, i64)> {
    let user_version = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let application_id = connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    Ok((user_version, application_id))
}

/// Bytes in pages that hold something, free pages left out.
fn used_bytes(connection: &Connection) -> SqlResult<i64> {
    connection.query_row(
        "SELECT (page_count - freelist_count) * page_size FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
        [],
        |row| row.get(0),
    )
}

/// Copy a leftover into memory and run this binary's migration on the copy.
/// The file itself is not changed.
fn migrated_in_memory(connection: &Connection) -> SqlResult<Store> {
    let mut memory = Connection::open_in_memory()?;
    rusqlite::backup::Backup::new(connection, &mut memory)?.run_to_completion(
        256,
        std::time::Duration::ZERO,
        None,
    )?;
    let store = Store::from_connection(
        memory,
        PathBuf::from(":memory:"),
        None,
        None,
        Arc::new(AtomicU8::new(INTERRUPT_NONE)),
    )?;
    store.init_schema()?;
    Ok(store)
}

fn load_official_schema() -> SqlResult<OfficialSchema> {
    let store = Store::open_ephemeral()?;
    Ok(OfficialSchema {
        schema_version: stored_schema_version(&store.conn)?,
        pragmas: version_pragmas(&store.conn)?,
        used_bytes: used_bytes(&store.conn)?,
        objects: describe_schema(&store.conn)?,
    })
}

fn official_schema() -> SqlResult<&'static OfficialSchema> {
    static SCHEMA: OnceLock<OfficialSchema> = OnceLock::new();
    if let Some(existing) = SCHEMA.get() {
        return Ok(existing);
    }
    let loaded = load_official_schema()?;
    Ok(SCHEMA.get_or_init(|| loaded))
}

/// Compare a leftover with the schema a fresh index builds in memory. A file
/// with no schema objects is empty. A different `schema_version`,
/// `user_version` or `application_id` means another version wrote it. An
/// older schema is migrated in memory first and counts as empty when the
/// copy is. Anything else from another version is `OtherVersion`.
/// Otherwise every table, trigger and view must match the fresh one exactly
/// after normalising, indexes, column types and `WITHOUT ROWID` included. An
/// object a fresh index has and the leftover lacks is fine. `meta` and real
/// FTS5 shadow tables may hold rows, because they keep module config without
/// project data. Any other table with rows means the leftover is not empty.
fn inspect_leftover_content(connection: &Connection) -> SqlResult<LeftoverContent> {
    let official = official_schema()?;
    // A table SQLite cannot describe, such as a virtual table whose module is
    // not built in, is not something a fresh index has.
    let Ok(objects) = describe_schema(connection) else {
        return Ok(LeftoverContent::Data);
    };
    let any_object: bool =
        connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master)", [], |row| {
            row.get(0)
        })?;
    if !any_object {
        return Ok(LeftoverContent::Empty);
    }
    if tables_hold_rows(connection, &objects).unwrap_or(true) {
        return Ok(LeftoverContent::Data);
    }
    let pragmas_match = version_pragmas(connection)? == official.pragmas;
    let stored = stored_schema_version(connection)?;
    if stored != official.schema_version || !pragmas_match {
        let found = stored.and_then(|value| value.parse::<u64>().ok());
        let current = official
            .schema_version
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok());
        // An older schema can only be compared after this binary migrates
        // it, so migrate a copy in memory. An empty older schema is never
        // bigger than twice a fresh one, so a bigger file is not copied.
        let older = matches!((found, current), (Some(found), Some(current)) if found < current);
        if older && pragmas_match && used_bytes(connection)? <= official.used_bytes * 2 {
            if let Ok(migrated) = migrated_in_memory(connection) {
                if inspect_leftover_content(&migrated.conn)? == LeftoverContent::Empty {
                    return Ok(LeftoverContent::Empty);
                }
            }
        }
        return Ok(LeftoverContent::OtherVersion { found });
    }
    for (key, description) in &objects {
        if official.objects.get(key) != Some(description) {
            return Ok(LeftoverContent::Data);
        }
    }
    if tables_hold_rows(connection, &objects).unwrap_or(true) {
        return Ok(LeftoverContent::Data);
    }
    // An index on no known table, such as one left after its table changed.
    let mut statement = connection.prepare(
        "SELECT tbl_name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%'",
    )?;
    let owners = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if owners
        .iter()
        .any(|owner| !objects.contains_key(&("table".to_string(), owner.clone())))
    {
        return Ok(LeftoverContent::Data);
    }
    Ok(LeftoverContent::Empty)
}

/// True when a table other than `meta` or a real FTS5 shadow table has a row.
fn tables_hold_rows(
    connection: &Connection,
    objects: &HashMap<(String, String), String>,
) -> SqlResult<bool> {
    let shadows = fts5_shadow_table_names(connection)?;
    for (kind, name) in objects.keys() {
        if kind != "table" || name == "meta" || shadows.contains(name) {
            continue;
        }
        let escaped = name.replace('"', "\"\"");
        let rows: i64 = connection.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM \"{escaped}\")"),
            [],
            |row| row.get(0),
        )?;
        if rows != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn connection_has_unbound_data(connection: &Connection) -> SqlResult<bool> {
    Ok(inspect_leftover_content(connection)? != LeftoverContent::Empty)
}

fn index_sidecar_exists(db_path: &Path, suffix: &str) -> bool {
    let mut sidecar = db_path.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar).exists()
}

fn unrooted_index_has_sidecars(db_path: &Path) -> bool {
    index_sidecar_exists(db_path, "-wal") || index_sidecar_exists(db_path, "-shm")
}

/// A leftover inspect handle. The optional snapshot keeps a private copy
/// alive when the original file cannot be opened immutably, so SQLite can
/// create sidecars only under that temporary directory.
struct InspectConnection {
    connection: Connection,
    _snapshot: Option<tempfile::TempDir>,
}

/// Inspect a leftover index without creating `-wal` or `-shm` beside it.
fn open_inspect_connection(db_path: &Path) -> SqlResult<InspectConnection> {
    // Canonicalise so a macOS path through `/var` (a symlink to `/private/var`)
    // still opens with `SQLITE_OPEN_NOFOLLOW`.
    let canonical = db_path
        .canonicalize()
        .unwrap_or_else(|_| db_path.to_path_buf());
    let db_path = canonical.as_path();
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    // Immutable open never creates sidecars, but it also ignores a `-wal`
    // beside the file, so a leftover whose latest root or rows exist only in
    // that journal would look empty. Use it only when there is no `-wal`.
    if !index_sidecar_exists(db_path, "-wal") {
        if let Ok(connection) =
            Connection::open_with_flags(&sqlite_readonly_uri(db_path, true)?, flags)
        {
            return Ok(InspectConnection {
                connection,
                _snapshot: None,
            });
        }
    }
    // A WAL-mode file with a missing or hot `-wal`, or a `-wal` without
    // `-shm`, cannot be opened with `mode=ro` on the original path: SQLite
    // would create `-shm` in a writable directory. Inspect a private copy
    // instead, so any sidecars stay in the temporary directory.
    open_inspect_connection_from_private_copy(db_path)
}

fn with_inspect_connection<T>(
    db_path: &Path,
    f: impl FnOnce(&Connection) -> SqlResult<T>,
) -> SqlResult<T> {
    let inspect = open_inspect_connection(db_path)?;
    f(&inspect.connection)
}

fn open_inspect_connection_from_private_copy(db_path: &Path) -> SqlResult<InspectConnection> {
    let parent = db_path
        .parent()
        .ok_or_else(|| rusqlite::Error::InvalidPath(db_path.to_path_buf()))?;
    let root = crate::bounded_fs::RootCapability::open(parent)
        .map_err(|error| sqlite_bounded_error("open inspect index parent", error))?;
    let file_name = db_path
        .file_name()
        .ok_or_else(|| rusqlite::Error::InvalidPath(db_path.to_path_buf()))?;
    let snapshot_dir = tempfile::Builder::new()
        .prefix("mastermind-inspect-index-")
        .tempdir()
        .map_err(|error| sqlite_io_error("create private inspect snapshot", error))?;
    // Canonicalise so a macOS path through `/var` still opens with NOFOLLOW.
    let snapshot_path = snapshot_dir
        .path()
        .canonicalize()
        .map_err(|error| sqlite_io_error("resolve private inspect snapshot", error))?
        .join(file_name);
    copy_inspect_snapshot_file(&root, db_path, &snapshot_path, "copy inspect index")?;
    let wal = sqlite_sidecar_path(db_path, "-wal");
    match crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(
        &root,
        &wal,
        crate::bounded_fs::ReadControl::default(),
    ) {
        Ok(Some(_)) => {
            copy_inspect_snapshot_file(
                &root,
                &wal,
                &sqlite_sidecar_path(&snapshot_path, "-wal"),
                "copy inspect index wal",
            )?;
        }
        Ok(None) => {}
        Err(error) => {
            return Err(sqlite_bounded_error("inspect leftover index wal", error));
        }
    }
    // The copy is private, so a writable open is safe: SQLite can create
    // `-shm` here and apply a copied `-wal`. The original path is untouched.
    let connection = Connection::open_with_flags(
        &snapshot_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    Ok(InspectConnection {
        connection,
        _snapshot: Some(snapshot_dir),
    })
}

fn copy_inspect_snapshot_file(
    root: &crate::bounded_fs::RootCapability,
    source: &Path,
    destination: &Path,
    label: &str,
) -> SqlResult<()> {
    let mut file =
        std::fs::File::create(destination).map_err(|error| sqlite_io_error(label, error))?;
    crate::bounded_fs::copy_regular_file_with_capability(
        root,
        source,
        READ_ONLY_SNAPSHOT_MAX_BYTES,
        crate::bounded_fs::ReadControl::default(),
        None,
        &mut file,
    )
    .map_err(|error| sqlite_bounded_error(label, error))?;
    Ok(())
}

/// Open the index file beneath `parent` without following links, creating it
/// when `existing` is `None`, and prove that SQLite holds the file inspected
/// before, or the one just created. Managed and explicit writable opens share it.
fn open_verified_index(
    parent: &crate::bounded_fs::RootCapability,
    path: &Path,
    existing: Option<crate::bounded_fs::StableFileIdentity>,
    label: &str,
) -> SqlResult<(Connection, crate::bounded_fs::StableFileIdentity)> {
    validate_writable_sidecars(parent, path)?;
    let expected = match existing {
        Some(identity) => identity,
        None => {
            let (file, identity) =
                crate::bounded_fs::create_regular_file_with_capability(parent, path, false)
                    .map_err(|error| sqlite_bounded_error(&format!("create {label}"), error))?;
            drop(file);
            identity
        }
    };
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let opened = inspect_opened_index(parent, path, label)?;
    let matches = if existing.is_some() {
        opened == expected
    } else {
        opened.same_object(expected)
    };
    if !matches {
        return Err(sqlite_snapshot_changed());
    }
    verify_sqlite_main_file_identity(&connection, expected)?;
    Ok((connection, expected))
}

/// After schema setup, the path must still name the file SQLite holds and
/// its sidecars must still be safe to write.
fn verify_opened_index(
    parent: &crate::bounded_fs::RootCapability,
    store: &Store,
    expected: crate::bounded_fs::StableFileIdentity,
    label: &str,
) -> SqlResult<()> {
    if !inspect_opened_index(parent, store.db_path(), label)?.same_object(expected) {
        return Err(sqlite_snapshot_changed());
    }
    verify_sqlite_main_file_identity(&store.conn, expected)?;
    validate_writable_sidecars(parent, store.db_path())
}

fn inspect_opened_index(
    parent: &crate::bounded_fs::RootCapability,
    path: &Path,
    label: &str,
) -> SqlResult<crate::bounded_fs::StableFileIdentity> {
    parent
        .verify()
        .map_err(|error| sqlite_bounded_error(&format!("verify {label} parent"), error))?;
    crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(
        parent,
        path,
        crate::bounded_fs::ReadControl::default(),
    )
    .map_err(|error| sqlite_bounded_error(&format!("verify {label} identity"), error))?
    .ok_or_else(sqlite_snapshot_changed)
}

impl Store {
    /// MCP serving may refresh only the canonical repository-owned index.
    /// Explicit custom paths are opened through the non-mutating snapshot
    /// reader, including when their schema is incompatible.
    fn resolve_work_tree_root(requested: &Path) -> SqlResult<PathBuf> {
        let metadata = std::fs::symlink_metadata(requested)
            .map_err(|error| sqlite_io_error("inspect serve root", error))?;
        if !metadata.file_type().is_symlink() {
            return Ok(requested.to_path_buf());
        }
        // A serve root may be a symlink to a work tree, as `cd` would follow.
        // Files under that resolved root, including `.mastermind`, stay nofollow.
        let canonical = requested
            .canonicalize()
            .map_err(|error| sqlite_io_error("resolve serve root", error))?;
        let canonical_metadata = std::fs::symlink_metadata(&canonical)
            .map_err(|error| sqlite_io_error("inspect resolved serve root", error))?;
        if canonical_metadata.file_type().is_symlink() || !canonical_metadata.file_type().is_dir() {
            return Err(sqlite_bounded_error(
                "open managed repository root",
                crate::bounded_fs::BoundedReadError::NotRegular,
            ));
        }
        Ok(canonical)
    }

    pub fn open_for_serve(
        db_path: impl AsRef<Path>,
        managed_root: Option<&Path>,
    ) -> SqlResult<Self> {
        let db_path = db_path.as_ref();
        let Some(managed_root) = managed_root else {
            return Self::open_read_only(db_path);
        };
        let requested_absolute = std::path::absolute(managed_root)
            .map_err(|error| sqlite_io_error("resolve managed repository root", error))?;
        let resolved_root = Self::resolve_work_tree_root(&requested_absolute)?;
        let root = crate::bounded_fs::RootCapability::open(&resolved_root)
            .map_err(|error| sqlite_bounded_error("open managed repository root", error))?;
        let expected = root.canonical_root().join(".mastermind/mmcg.db");
        let requested_expected = requested_absolute.join(".mastermind/mmcg.db");
        let selected = std::path::absolute(db_path)
            .map_err(|error| sqlite_io_error("resolve managed index", error))?;
        if selected != expected && selected != requested_expected {
            return Self::open_read_only_for_root(&selected, root.canonical_root());
        }
        let work_tree = crate::git::probe_work_tree(root.canonical_root());
        let in_git = matches!(work_tree, crate::git::WorkTreeProbe::Inside);
        let outside_reason = if work_tree == crate::git::WorkTreeProbe::Unavailable {
            ServeRefusal::GitUnavailable
        } else {
            ServeRefusal::OutsideGitWorkTree
        };
        let Some(state) = inspect_managed_index_directory(&root)? else {
            if !in_git {
                return Self::open_non_repository_serve(root.canonical_root(), outside_reason);
            }
            root.ensure_directory(Path::new(".mastermind"))
                .map_err(|error| sqlite_bounded_error("create managed index directory", error))?;
            let state =
                crate::bounded_fs::RootCapability::open(&root.canonical_root().join(".mastermind"))
                    .map_err(|error| sqlite_bounded_error("open managed index directory", error))?;
            return Self::open_managed_serve_index(root, state, None, expected);
        };
        let existing_identity =
            crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(
                &state,
                &expected,
                crate::bounded_fs::ReadControl::default(),
            )
            .map_err(|error| sqlite_bounded_error("inspect managed index", error))?;
        if existing_identity.is_none() && !in_git {
            return Self::open_non_repository_serve(root.canonical_root(), outside_reason);
        }
        if existing_identity.is_some() {
            // Outside a Git work tree, never open a leftover index, even when
            // it records this folder as its root. Leave the file as it is.
            if !in_git {
                return Self::open_non_repository_serve(root.canonical_root(), outside_reason);
            }
            // Inspect without a write-capable open, so declining a leftover
            // cannot create `-wal` or `-shm`. The CLI uses the same check, so
            // an unrooted leftover with data, or one that records another
            // root, is never opened, not even read-only.
            if let Some(issue) =
                Self::inspect_managed_index_trust(&expected, root.canonical_root())?
            {
                return Self::open_non_repository_serve(
                    root.canonical_root(),
                    issue.serve_refusal(),
                );
            }
        }
        let (connection, expected_identity) =
            open_verified_index(&state, &expected, existing_identity, "managed index")?;
        root.verify()
            .map_err(|error| sqlite_bounded_error("verify managed repository root", error))?;
        connection.execute_batch(WRITER_PRAGMAS)?;
        let mut store = Self::from_connection(
            connection,
            expected,
            None,
            None,
            Arc::new(AtomicU8::new(INTERRUPT_NONE)),
        )?;
        store.managed_root = Some(root.canonical_root().to_path_buf());
        store.serve_root = Some(root.canonical_root().to_path_buf());
        store.init_schema()?;
        root.verify()
            .map_err(|error| sqlite_bounded_error("verify managed repository root", error))?;
        verify_opened_index(&state, &store, expected_identity, "managed index")?;
        Ok(store)
    }

    fn open_managed_serve_index(
        root: crate::bounded_fs::RootCapability,
        state: crate::bounded_fs::RootCapability,
        existing_identity: Option<crate::bounded_fs::StableFileIdentity>,
        expected: PathBuf,
    ) -> SqlResult<Self> {
        let (connection, expected_identity) =
            open_verified_index(&state, &expected, existing_identity, "managed index")?;
        root.verify()
            .map_err(|error| sqlite_bounded_error("verify managed repository root", error))?;
        connection.execute_batch(WRITER_PRAGMAS)?;
        let mut store = Self::from_connection(
            connection,
            expected,
            None,
            None,
            Arc::new(AtomicU8::new(INTERRUPT_NONE)),
        )?;
        store.managed_root = Some(root.canonical_root().to_path_buf());
        store.serve_root = Some(root.canonical_root().to_path_buf());
        store.init_schema()?;
        root.verify()
            .map_err(|error| sqlite_bounded_error("verify managed repository root", error))?;
        verify_opened_index(&state, &store, expected_identity, "managed index")?;
        Ok(store)
    }

    fn open_non_repository_serve(root: &Path, reason: ServeRefusal) -> SqlResult<Self> {
        let mut store = Self::open_ephemeral()?;
        store.serve_root = Some(root.to_path_buf());
        store.not_a_repository = true;
        store.serve_refusal = Some(reason);
        Ok(store)
    }

    pub(crate) fn not_a_repository(&self) -> bool {
        self.not_a_repository
    }

    pub(crate) fn serve_refusal(&self) -> Option<ServeRefusal> {
        self.serve_refusal
    }

    /// Inspect a leftover default index without a writable open. `None` means
    /// the file is missing or is trusted enough to open later.
    pub fn inspect_managed_index_trust(
        db_path: &Path,
        work_tree: &Path,
    ) -> SqlResult<Option<IndexTrustIssue>> {
        if !db_path.is_file() {
            return Ok(None);
        }
        let (stored_root, content) = with_inspect_connection(db_path, |inspect| {
            let stored_root = connection_index_root(inspect)?;
            let content = match stored_root {
                Some(_) => None,
                None => Some(inspect_leftover_content(inspect)?),
            };
            Ok((stored_root, content))
        })?;
        match (stored_root.as_deref(), content) {
            (None, Some(LeftoverContent::OtherVersion { found })) => {
                Ok(Some(IndexTrustIssue::LeftoverOtherVersion { found }))
            }
            (None, Some(LeftoverContent::Empty)) if !unrooted_index_has_sidecars(db_path) => {
                Ok(None)
            }
            (None, _) => Ok(Some(IndexTrustIssue::LeftoverUnrooted)),
            (Some(stored), _) => {
                let stored = PathBuf::from(stored).canonicalize().ok();
                let work_tree = work_tree.canonicalize().ok();
                match (stored, work_tree) {
                    (Some(stored), Some(work_tree)) if stored == work_tree => Ok(None),
                    _ => Ok(Some(IndexTrustIssue::OtherRoot)),
                }
            }
        }
    }

    pub(crate) fn has_unbound_graph_data(&self) -> SqlResult<bool> {
        connection_has_unbound_data(&self.conn)
    }

    pub fn open(db_path: impl AsRef<Path>) -> SqlResult<Self> {
        Self::open_writable(db_path.as_ref(), true, true)
    }

    /// Open an existing index for an operation that is explicitly going to
    /// mutate it. Unlike [`Store::open`], this never creates the database or
    /// its parent directories if the selected index disappears.
    pub fn open_existing(db_path: impl AsRef<Path>) -> SqlResult<Self> {
        Self::open_writable(db_path.as_ref(), false, true)
    }

    /// Open an existing writable index without creating or migrating its
    /// schema. Workflow controllers use this to reject stale indexes before
    /// performing an intentional refresh.
    pub(crate) fn open_existing_without_migration(db_path: impl AsRef<Path>) -> SqlResult<Self> {
        Self::open_writable(db_path.as_ref(), false, false)
    }

    fn open_writable(
        db_path: &Path,
        create_if_missing: bool,
        initialize_schema: bool,
    ) -> SqlResult<Self> {
        let (parent, db_path) = if create_if_missing {
            crate::bounded_fs::prepare_file_target(db_path)
                .map_err(|error| sqlite_bounded_error("prepare writable index", error))?
        } else {
            crate::bounded_fs::open_file_target(db_path)
                .map_err(|error| sqlite_bounded_error("open writable index parent", error))?
        };
        let existing_identity =
            match crate::bounded_fs::inspect_direct_regular_file_identity_with_capability(
                &parent,
                &db_path,
                crate::bounded_fs::ReadControl::default(),
            ) {
                Ok(identity) => identity,
                Err(error) => return Err(sqlite_bounded_error("inspect writable index", error)),
            };
        if existing_identity.is_none() {
            if !create_if_missing {
                return Err(sqlite_io_error(
                    "open existing writable index",
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("index `{}` does not exist", db_path.display()),
                    ),
                ));
            }
            crate::bounded_fs::inspect_absent_path(
                &parent,
                &db_path,
                crate::bounded_fs::ReadControl::default(),
            )
            .map_err(|error| sqlite_bounded_error("inspect writable index", error))?
            .ok_or_else(sqlite_snapshot_changed)?;
        }
        let (conn, expected_identity) =
            open_verified_index(&parent, &db_path, existing_identity, "writable index")?;
        conn.execute_batch(WRITER_PRAGMAS)?;
        let store = Self::from_connection(
            conn,
            db_path,
            None,
            None,
            Arc::new(AtomicU8::new(INTERRUPT_NONE)),
        )?;
        if initialize_schema {
            store.init_schema()?;
        } else {
            refuse_newer_index(&store.conn)?;
        }
        verify_opened_index(&parent, &store, expected_identity, "writable index")?;
        Ok(store)
    }

    /// Create a schema-compatible graph shell for checks that explicitly
    /// permit no repository index. It has no filesystem side effects and no
    /// repository identity, so callers cannot mistake it for durable evidence.
    pub(crate) fn open_ephemeral() -> SqlResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            PRAGMA synchronous = OFF;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -65536;
            "#,
        )?;
        let store = Self::from_connection(
            conn,
            PathBuf::from(":memory:"),
            None,
            None,
            Arc::new(AtomicU8::new(INTERRUPT_NONE)),
        )?;
        store.init_schema()?;
        Ok(store)
    }

    /// Open an existing index for query-only surfaces such as Lens.
    ///
    /// Unlike [`Store::open`], this never creates parent directories, creates
    /// a database or WAL, changes journal settings, or runs schema
    /// initialization. A missing or outdated index remains an explicit
    /// operator error instead of a read-only command mutating repository state
    /// while diagnosing it. The database and active WAL are copied through
    /// no-follow SQLite handles into one bounded private snapshot. Durable
    /// database and WAL bytes remain unchanged; SQLite may update reader marks
    /// in an existing shared-memory sidecar while taking the snapshot. Special
    /// files cannot block SQLite startup.
    /// Long-running callers must reject a result if the source database or WAL
    /// changes during the query, as Lens does around each refresh.
    pub fn open_read_only(db_path: impl AsRef<Path>) -> SqlResult<Self> {
        Self::open_read_only_with_deadline(db_path, None)
    }

    /// Bind read-only source delivery to an approved root without granting
    /// managed-index creation, schema migration or refresh authority.
    pub fn open_read_only_for_root(db_path: impl AsRef<Path>, root: &Path) -> SqlResult<Self> {
        let root = crate::bounded_fs::RootCapability::open(root)
            .map_err(|error| sqlite_bounded_error("open read-only repository root", error))?;
        let mut store = Self::open_read_only(db_path)?;
        root.verify()
            .map_err(|error| sqlite_bounded_error("verify read-only repository root", error))?;
        store.serve_root = Some(root.canonical_root().to_path_buf());
        Ok(store)
    }

    pub(crate) fn open_read_only_with_deadline(
        db_path: impl AsRef<Path>,
        request_deadline: Option<Instant>,
    ) -> SqlResult<Self> {
        let requested_path = db_path.as_ref();
        let db_path = std::path::absolute(requested_path)
            .map_err(|error| sqlite_io_error("resolve read-only index", error))?;
        let snapshot_budget = SnapshotCopyBudget::for_request(request_deadline);
        let (conn, snapshot_dir, source_snapshot_state) =
            open_private_index_snapshot(&db_path, snapshot_budget)?;
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;
            PRAGMA cache_size = -65536;
            "#,
        )?;
        let store = Self::from_connection(
            conn,
            db_path,
            Some(snapshot_dir),
            Some(source_snapshot_state),
            Arc::new(AtomicU8::new(INTERRUPT_NONE)),
        )?;
        refuse_newer_index(&store.conn)?;
        // Normalize only the private copy before sealing it for queries.
        store.with_work_budget(
            WorkBudget {
                deadline: Some(
                    snapshot_budget
                        .deadline
                        .saturating_duration_since(Instant::now()),
                ),
                op_ticks: None,
            },
            || store.ensure_production_classification(),
        )?;
        store.ensure_source_snapshot_current()?;
        store.conn.execute_batch("PRAGMA query_only = ON;")?;
        Ok(store)
    }

    /// Clone the exact connection snapshot into a private writable database.
    ///
    /// Temporal analysis uses this to rewind changed files to a Git baseline
    /// without checking out files or mutating the repository index. `VACUUM
    /// INTO` reads through this connection, so rows that came from an active
    /// WAL snapshot are retained. The only writes land under a temporary
    /// directory owned by the returned [`Store`].
    pub(crate) fn private_writable_snapshot(&self) -> SqlResult<Self> {
        let state = index_file_state(&self.db_path)?;
        let source_bytes = state
            .database
            .len
            .checked_add(state.wal.as_ref().map_or(0, |wal| wal.len))
            .ok_or_else(sqlite_snapshot_too_large)?;
        if source_bytes > READ_ONLY_SNAPSHOT_MAX_BYTES {
            return Err(sqlite_snapshot_too_large());
        }
        let snapshot_dir = tempfile::Builder::new()
            .prefix("mastermind-temporal-index-")
            .tempdir()
            .map_err(|error| sqlite_io_error("create temporal index snapshot", error))?;
        // A managed source connection carries SQLITE_OPEN_NOFOLLOW. SQLite
        // applies that policy to `VACUUM INTO` as well, so canonicalize the
        // private directory first on systems where the temp root (for example
        // macOS `/var`) is itself a symlink.
        let snapshot_path = snapshot_dir
            .path()
            .canonicalize()
            .map_err(|error| sqlite_io_error("resolve temporal index snapshot", error))?
            .join("mmcg.db");
        let vacuum_target = sqlite_vacuum_target(&snapshot_path)?;
        let snapshot_root = crate::bounded_fs::RootCapability::open(
            snapshot_path
                .parent()
                .ok_or_else(|| rusqlite::Error::InvalidPath(snapshot_path.clone()))?,
        )
        .map_err(|error| sqlite_bounded_error("open temporal snapshot directory", error))?;
        let query_only = self
            .conn
            .query_row("PRAGMA query_only", [], |row| row.get::<_, i64>(0))?
            != 0;
        if query_only {
            self.conn.execute_batch("PRAGMA query_only = OFF;")?;
        }
        let vacuum = self.conn.execute("VACUUM INTO ?1", params![vacuum_target]);
        let restore = if query_only {
            self.conn.execute_batch("PRAGMA query_only = ON;")
        } else {
            Ok(())
        };
        vacuum?;
        restore?;

        let expected_identity = crate::bounded_fs::read_regular_file_with_capability(
            &snapshot_root,
            &snapshot_path,
            u64::MAX,
            0,
            crate::bounded_fs::ReadControl::default(),
        )
        .map_err(|error| sqlite_bounded_error("inspect temporal index snapshot", error))?
        .identity;
        validate_writable_sidecars(&snapshot_root, &snapshot_path)?;
        let conn = Connection::open_with_flags(
            &snapshot_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        snapshot_root
            .verify()
            .map_err(|error| sqlite_bounded_error("verify temporal snapshot directory", error))?;
        let opened_identity = crate::bounded_fs::read_regular_file_with_capability(
            &snapshot_root,
            &snapshot_path,
            u64::MAX,
            0,
            crate::bounded_fs::ReadControl::default(),
        )
        .map_err(|error| sqlite_bounded_error("verify temporal index snapshot", error))?
        .identity;
        if !opened_identity.same_object(expected_identity) {
            return Err(sqlite_snapshot_changed());
        }
        conn.execute_batch(WRITER_PRAGMAS)?;
        validate_writable_sidecars(&snapshot_root, &snapshot_path)?;
        // Sharing the marker lets the request's cancel handle stop work here.
        let snapshot = Self::from_connection(
            conn,
            snapshot_path,
            Some(snapshot_dir),
            None,
            Arc::clone(&self.interrupt_source),
        )?;
        snapshot.set_default_work_budget(self.default_work_budget());
        if !snapshot.schema_current()? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        snapshot.init_schema()?;
        Ok(snapshot)
    }

    pub fn schema_current(&self) -> SqlResult<bool> {
        let meta_exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !meta_exists {
            return Ok(false);
        }
        if self.meta_value("schema_version")?.as_deref() != Some(SCHEMA_VERSION) {
            return Ok(false);
        }
        // Read-only opens never run `init_schema`, so an index written before
        // an additive table existed must fail here, not inside a tool query.
        let present: i64 = self.conn.query_row(
            &format!(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ({})",
                vec!["?"; TOOL_TABLES.len()].join(",")
            ),
            rusqlite::params_from_iter(TOOL_TABLES),
            |row| row.get(0),
        )?;
        if present != TOOL_TABLES.len() as i64 {
            return Ok(false);
        }
        added_columns_present(&self.conn)
    }

    pub(crate) fn managed_root(&self) -> Option<&Path> {
        self.managed_root.as_deref()
    }

    pub(crate) fn serve_root(&self) -> Option<&Path> {
        self.serve_root.as_deref()
    }

    pub(crate) fn read_source(
        &mut self,
        path: &str,
        task: &str,
        start: u32,
        end: Option<u32>,
        previous: Option<&str>,
    ) -> Result<crate::source_read::Delivery, crate::source_read::Error> {
        let root = self
            .serve_root()
            .ok_or(crate::source_read::Error::InvalidSelection)?;
        let interrupted = || self.work_interrupted();
        let snapshot = crate::source_read::load(
            root,
            path,
            crate::bounded_fs::ReadControl {
                deadline: None,
                interrupted: Some(&interrupted),
            },
        )?;
        self.source_read_receipts
            .deliver(snapshot, task, start, end, previous)
    }

    fn from_connection(
        conn: Connection,
        db_path: PathBuf,
        snapshot_dir: Option<tempfile::TempDir>,
        source_snapshot_state: Option<IndexFileState>,
        interrupt_source: Arc<AtomicU8>,
    ) -> SqlResult<Self> {
        let mut store = Self {
            conn,
            _snapshot_dir: snapshot_dir.map(SnapshotDirectory::new),
            db_path,
            source_snapshot_state,
            guard_stack: RefCell::new(Vec::new()),
            active_frame: Arc::new(Mutex::new(None)),
            ops_counter: Arc::new(AtomicU64::new(0)),
            interrupt_source,
            default_budget: Cell::new(WorkBudget::from_millis(DEFAULT_SERVE_BUDGET_MS)),
            managed_root: None,
            serve_root: None,
            not_a_repository: false,
            serve_refusal: None,
            source_read_receipts: crate::source_read::Receipts::default(),
            rust_cli_cache: Default::default(),
            extractor_rebuild: Cell::new(None),
        };
        let handler = store.work_budget_handler();
        store.conn.progress_handler(1_000, Some(handler))?;
        Ok(store)
    }

    pub(crate) fn connection_changes(&self) -> u64 {
        self.conn.total_changes()
    }

    pub(crate) fn note_extractor_rebuild(&self, files_indexed: u32) {
        self.extractor_rebuild.set(Some(files_indexed));
    }

    pub(crate) fn take_extractor_rebuild(&self) -> Option<u32> {
        self.extractor_rebuild.take()
    }

    /// The work budget applied at MCP tool dispatch / CLI query boundaries
    /// unless a call site installs a tighter one. Defaults to
    /// [`DEFAULT_SERVE_BUDGET_MS`]; callers (`main.rs`, `commands/query.rs`)
    /// override it once at startup from `MMCG_QUERY_BUDGET_MS`.
    pub fn default_work_budget(&self) -> WorkBudget {
        self.default_budget.get()
    }

    /// Remaining effective budget of the innermost active guard. Separate
    /// private SQLite snapshots use this to preserve the parent request's
    /// deadline and operation cap instead of starting a fresh allowance.
    pub(crate) fn remaining_work_budget(&self) -> WorkBudget {
        let stack = self.guard_stack.borrow();
        let Some(frame) = stack.last() else {
            return self.default_work_budget();
        };
        let now = Instant::now();
        WorkBudget {
            deadline: frame
                .deadline
                .map(|deadline| deadline.saturating_duration_since(now)),
            op_ticks: frame.op_cap.map(|cap| {
                let used = self
                    .ops_counter
                    .load(Ordering::Relaxed)
                    .saturating_sub(frame.ops_baseline);
                cap.saturating_sub(used)
            }),
        }
    }

    /// Absolute deadline of the active outer request. Filesystem and Git work
    /// consume this exact deadline instead of converting the default duration
    /// into a fresh allowance for each phase.
    pub(crate) fn request_deadline(&self) -> Option<Instant> {
        self.guard_stack
            .borrow()
            .last()
            .and_then(|frame| frame.deadline)
    }

    pub(crate) fn work_budget_depth(&self) -> usize {
        self.guard_stack.borrow().len()
    }

    /// Cooperative check for non-SQL phases inside a guarded graph request.
    /// It shares the same cancel/budget marker used by SQLite so transports
    /// keep returning `cancelled` and `work_limit_exceeded` consistently.
    pub(crate) fn work_interrupted(&self) -> bool {
        if self.interrupt_source.load(Ordering::SeqCst) == INTERRUPT_CANCEL {
            return true;
        }
        let expired = self
            .guard_stack
            .borrow()
            .last()
            .is_some_and(|frame| frame.expired(&self.ops_counter));
        if expired {
            self.interrupt_source
                .store(INTERRUPT_BUDGET, Ordering::SeqCst);
        }
        expired
    }

    /// Override the default work budget directly — used by tests that need an
    /// exact, non-env-driven budget (e.g. a budget that is already expired at
    /// install time).
    pub fn set_default_work_budget(&self, budget: WorkBudget) {
        self.default_budget.set(budget);
    }

    /// Override the default work budget from a millisecond value, applying
    /// the "0 = unlimited" convention.
    pub fn set_default_work_budget_ms(&self, budget_ms: u64) {
        self.set_default_work_budget(WorkBudget::from_millis(budget_ms));
    }

    /// Push a new guard frame whose effective deadline/op cap are the min of
    /// its own values and whatever remains of the parent frame (if any), then
    /// publishes the new top frame to the progress handlers. The stack is the
    /// only writer of that frame; nothing else may call
    /// `Connection::progress_handler` on this connection. Returns `true`
    /// when the newly pushed frame is *already* exhausted (e.g. a zero
    /// budget) — callers must not run the guarded work in that case.
    pub fn push_work_budget(&self, budget: WorkBudget) -> bool {
        let mut stack = self.guard_stack.borrow_mut();
        let now = Instant::now();
        let own_deadline = budget.deadline.map(|d| now + d);
        let frame = match stack.last() {
            Some(parent) => {
                let parent_remaining_ops = parent.op_cap.map(|cap| {
                    let used = self
                        .ops_counter
                        .load(Ordering::Relaxed)
                        .saturating_sub(parent.ops_baseline);
                    cap.saturating_sub(used)
                });
                let deadline = match (own_deadline, parent.deadline) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, other) => other,
                };
                let op_cap = match (budget.op_ticks, parent_remaining_ops) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, other) => other,
                };
                GuardFrame {
                    deadline,
                    op_cap,
                    ops_baseline: self.ops_counter.load(Ordering::Relaxed),
                }
            }
            None => GuardFrame {
                deadline: own_deadline,
                op_cap: budget.op_ticks,
                ops_baseline: self.ops_counter.load(Ordering::Relaxed),
            },
        };
        let expired = frame.expired(&self.ops_counter);
        stack.push(frame);
        drop(stack);
        self.publish_active_frame();
        if expired && self.interrupt_source.load(Ordering::SeqCst) != INTERRUPT_CANCEL {
            self.interrupt_source
                .store(INTERRUPT_BUDGET, Ordering::SeqCst);
        }
        expired
    }

    /// Pop the innermost guard frame and publish the parent frame (or none
    /// when the stack is empty).
    pub fn pop_work_budget(&self) {
        self.guard_stack.borrow_mut().pop();
        self.publish_active_frame();
    }

    fn publish_active_frame(&self) {
        let top = self.guard_stack.borrow().last().copied();
        *self
            .active_frame
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = top;
    }

    /// Scratch queries consume the same request deadline, cancellation marker
    /// and operation counter as the serving connection.
    pub(crate) fn inherit_work_budget(&self, connection: &mut Connection) -> SqlResult<()> {
        connection.progress_handler(1_000, Some(self.work_budget_handler()))
    }

    /// Without an active frame the handler neither counts nor interrupts, so
    /// unguarded work runs as if no handler were installed.
    fn work_budget_handler(&self) -> impl FnMut() -> bool + Send + 'static {
        let active_frame = Arc::clone(&self.active_frame);
        let ops_counter = Arc::clone(&self.ops_counter);
        let interrupt_source = Arc::clone(&self.interrupt_source);
        move || {
            let top = *active_frame.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(frame) = top else {
                return false;
            };
            ops_counter.fetch_add(1, Ordering::Relaxed);
            if interrupt_source.load(Ordering::SeqCst) == INTERRUPT_CANCEL {
                true
            } else if frame.expired(&ops_counter) {
                interrupt_source.store(INTERRUPT_BUDGET, Ordering::SeqCst);
                true
            } else {
                false
            }
        }
    }

    /// Run `f` under `budget`, composed via min with whatever guard is
    /// already installed (if any). This is the single owner of the
    /// connection's progress handler — no code path may install one outside
    /// this stack. On budget expiry (own or inherited), `f` is not run at all
    /// if the effective budget is already exhausted at push time; otherwise
    /// SQLite raises `SQLITE_INTERRUPT`, surfaced here as a matchable
    /// `rusqlite::Error::SqliteFailure` with `ErrorCode::OperationInterrupted`.
    pub fn with_work_budget<T>(
        &self,
        budget: WorkBudget,
        f: impl FnOnce() -> SqlResult<T>,
    ) -> SqlResult<T> {
        if self.push_work_budget(budget) {
            self.pop_work_budget();
            return Err(Self::interrupted_error());
        }
        let result = f();
        self.pop_work_budget();
        result
    }

    /// Run a deliberately narrower, recoverable precision budget below an
    /// already-active request guard. If only this local frame expires, consume
    /// its budget marker after restoring the still-live parent. Request expiry
    /// and cancellation remain marked for the transport to map normally.
    fn with_local_work_budget<T>(
        &self,
        budget: WorkBudget,
        f: impl FnOnce() -> SqlResult<T>,
    ) -> SqlResult<T> {
        let had_parent = self.work_budget_depth() > 0;
        let interrupt_before = self.interrupt_source.load(Ordering::SeqCst);
        let result = self.with_work_budget(budget, f);
        let parent_expired = self
            .guard_stack
            .borrow()
            .last()
            .is_some_and(|frame| frame.expired(&self.ops_counter));
        if had_parent && interrupt_before == INTERRUPT_NONE && !parent_expired {
            let _ = self.interrupt_source.compare_exchange(
                INTERRUPT_BUDGET,
                INTERRUPT_NONE,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
        result
    }

    fn interrupted_error() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            Some("query interrupted: work budget exceeded".to_string()),
        )
    }

    /// Read and clear which mechanism raised the most recent interrupt (if
    /// any) — single-shot so a stale value from an earlier, internally
    /// recovered interrupt (e.g. `change_impact`'s graph-portion degrade)
    /// never leaks into the next check.
    pub fn take_interrupt_source(&self) -> Option<InterruptSource> {
        match self.interrupt_source.swap(INTERRUPT_NONE, Ordering::SeqCst) {
            INTERRUPT_BUDGET => Some(InterruptSource::Budget),
            INTERRUPT_CANCEL => Some(InterruptSource::Cancel),
            _ => None,
        }
    }

    pub(crate) fn interrupt_source(&self) -> Option<InterruptSource> {
        match self.interrupt_source.load(Ordering::SeqCst) {
            INTERRUPT_BUDGET => Some(InterruptSource::Budget),
            INTERRUPT_CANCEL => Some(InterruptSource::Cancel),
            _ => None,
        }
    }

    /// Consume a handled budget marker without clearing a cancel that won the
    /// race. Reserved for recoverable local precision limits.
    pub(crate) fn consume_budget_interrupt(&self) -> bool {
        self.interrupt_source
            .compare_exchange(
                INTERRUPT_BUDGET,
                INTERRUPT_NONE,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// A cloneable, cross-thread handle that marks the interrupt source as
    /// `Cancel` and aborts whatever statement is currently running on this
    /// connection. Used by `serve_io`'s reader thread to implement client
    /// cancel notifications.
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            interrupt_source: self.interrupt_source.clone(),
            sqlite: Arc::new(self.conn.get_interrupt_handle()),
        }
    }

    /// Stable long-running SQLite work for interrupt-path tests. Keeping the
    /// query behind `Store` lets MCP watchdog tests exercise the real
    /// cross-thread `InterruptHandle` without manufacturing a large fixture.
    #[cfg(test)]
    pub(crate) fn run_interrupt_probe(&self, budget: WorkBudget) -> SqlResult<i64> {
        self.with_work_budget(budget, || {
            self.conn
                .prepare(
                    "WITH RECURSIVE cnt(x) AS (
                     SELECT 1
                     UNION ALL
                     SELECT x + 1 FROM cnt WHERE x < 100000000
                 )
                 SELECT count(*) FROM cnt",
                )?
                .query_row([], |row| row.get(0))
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Exclusive cross-process lock for one index write: an index run, a
    /// refresh, a watcher update, or a fact or SCIP import. Readers and
    /// schema migration, which runs in one IMMEDIATE transaction, never take it. A writer waits
    /// until the request deadline or [`WRITER_LOCK_TIMEOUT`], whichever comes
    /// first, then gets a retryable busy error. Private snapshots and
    /// in-memory stores have no other writer, so they need no lock.
    pub(crate) fn lock_writer(&self) -> SqlResult<Option<crate::bounded_fs::StableFileLock>> {
        if self._snapshot_dir.is_some() || self.db_path == Path::new(":memory:") {
            return Ok(None);
        }
        let mut lock_path = self.db_path.as_os_str().to_os_string();
        lock_path.push(WRITER_LOCK_SUFFIX);
        let (root, lock_path) = crate::bounded_fs::prepare_file_target(Path::new(&lock_path))
            .map_err(|error| sqlite_bounded_error("open index writer lock", error))?;
        let timeout = Instant::now() + WRITER_LOCK_TIMEOUT;
        let deadline = self
            .request_deadline()
            .map_or(timeout, |deadline| deadline.min(timeout));
        loop {
            match crate::bounded_fs::try_locked_regular_file_with_capability(&root, &lock_path) {
                Ok(lock) => return Ok(Some(lock)),
                Err(crate::bounded_fs::BoundedReadError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(sqlite_bounded_error("lock index writer", error)),
            }
            if self.interrupt_source.load(Ordering::SeqCst) == INTERRUPT_CANCEL {
                return Err(Self::interrupted_error());
            }
            if Instant::now() >= deadline {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("another process is writing the index".into()),
                ));
            }
            // The standard library has no timed file lock. The poll interval limits the
            // extra wait after another writer releases the lock.
            std::thread::sleep(WRITER_LOCK_POLL);
        }
    }

    fn init_schema(&self) -> SqlResult<()> {
        refuse_newer_index(&self.conn)?;
        // A current schema needs no DDL, so opening it takes no write lock and
        // never waits behind a running index.
        if self.graph_schema_current()? && self.concept_schema_objects_current()? {
            return self.with_work_budget(self.default_work_budget(), || {
                self.ensure_production_classification()
            });
        }
        let stored = stored_schema_version(&self.conn)?;
        if stored.as_deref() == Some(SCHEMA_VERSION) {
            // Repair a partially missing FTS5 corpus before the general
            // CREATE TABLE batch asks SQLite to initialize its broken
            // virtual-table module. The rebuilt corpus remains dirty until
            // a successful full index finalizes it.
            self.ensure_concept_schema()?;
        }
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        // Another process may have migrated while this one waited for the lock.
        refuse_newer_index(&tx)?;
        let stored = stored_schema_version(&tx)?;
        if stored.is_some() && stored.as_deref() != Some(SCHEMA_VERSION) {
            // An older derived graph schema is dropped and rebuilt by the next
            // index, while repository identity and the durable auxiliary
            // channels stay. Keeping `index_root` is essential: otherwise
            // retained history rows make the next in-place index
            // run look like unsafe, unbound data.
            eprintln!(
                "[mmcg] schema version mismatch (have {:?}, need {}). Rebuilding — re-run `mastermind index <root>` to repopulate.",
                stored, SCHEMA_VERSION
            );
            tx.execute_batch(CONCEPT_SCHEMA_DROP_SQL)?;
            tx.execute_batch(
                r#"
                DROP TABLE IF EXISTS edges;
                DROP TABLE IF EXISTS symbols;
                DROP TABLE IF EXISTS files;
                DROP TABLE IF EXISTS task_specs;
                DROP TABLE IF EXISTS task_specs_fts;
                "#,
            )?;
        }
        tx.execute_batch(GRAPH_SCHEMA_DDL)?;
        // CREATE TABLE IF NOT EXISTS keeps an older table as it is, so columns
        // added later are added here. A failed add fails the open and rolls
        // the whole migration back.
        for (table, column, definition) in ADDED_COLUMNS {
            if !column_exists(&tx, table, column)? {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ))?;
            }
        }
        // Stamp the active version on first init and after a derived-schema
        // rebuild. Other metadata — especially index_root — remains intact.
        tx.execute(
            "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION],
        )?;
        tx.commit()?;
        self.ensure_concept_schema()?;
        self.with_work_budget(self.default_work_budget(), || {
            self.ensure_production_classification()
        })?;
        Ok(())
    }

    /// Every object and column the graph DDL creates exists at the current
    /// schema version.
    fn graph_schema_current(&self) -> SqlResult<bool> {
        if stored_schema_version(&self.conn)?.as_deref() != Some(SCHEMA_VERSION) {
            return Ok(false);
        }
        let names = graph_schema_object_names();
        let present: i64 = self.conn.query_row(
            &format!(
                "SELECT count(DISTINCT name) FROM sqlite_master WHERE name IN ({})",
                vec!["?"; names.len()].join(",")
            ),
            rusqlite::params_from_iter(&names),
            |row| row.get(0),
        )?;
        if present != names.len() as i64 {
            return Ok(false);
        }
        added_columns_present(&self.conn)
    }

    /// Update a derived path classification without reparsing or replacing graph rows.
    /// Read-only callers apply this only to their private SQLite copy.
    fn ensure_production_classification(&self) -> SqlResult<()> {
        let tables: i64 = self.conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('meta','files','symbols')",
            [], |row| row.get(0),
        )?;
        if tables != 3 {
            return Ok(());
        }
        for (table, required) in [
            ("files", ["path", "production"]),
            ("symbols", ["file_path", "production"]),
        ] {
            let mut statement = self.conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let mut rows = statement.query([])?;
            let mut found = 0;
            while let Some(row) = rows.next()? {
                if self.work_interrupted() {
                    return Err(Self::interrupted_error());
                }
                let column: String = row.get(1)?;
                if required.contains(&column.as_str()) {
                    found += 1;
                }
            }
            if found != required.len() {
                return Ok(());
            }
        }
        let transaction = self.conn.unchecked_transaction()?;
        let mut repaired = false;
        for (name, event) in [
            ("production_files_ai", "AFTER INSERT ON files"),
            (
                "production_files_au",
                "AFTER UPDATE OF path,production ON files",
            ),
            ("production_symbols_ai", "AFTER INSERT ON symbols"),
            (
                "production_symbols_au",
                "AFTER UPDATE OF file_path,production ON symbols",
            ),
        ] {
            let ddl = format!(
                "CREATE TRIGGER {name} {event} BEGIN
                 INSERT INTO meta(key,value) VALUES ('{PRODUCTION_CLASSIFICATION_META_KEY}','dirty')
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE meta.value<>excluded.value;
                 END;"
            );
            let existing = schema_object_sql(&transaction, "trigger", name)?;
            if existing
                .as_deref()
                .map(|sql| normalized_schema_sql(sql.trim_end_matches(';')))
                != Some(normalized_schema_sql(ddl.trim_end_matches(';')))
            {
                transaction.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))?;
                transaction.execute_batch(&ddl)?;
                repaired = true;
            }
        }
        // Older runtimes retain these triggers, so their writes revoke the stamp.
        // Reinstalling a missing guard also requires recalculating existing flags.
        let version: Option<String> = transaction
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                [PRODUCTION_CLASSIFICATION_META_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if !repaired && version.as_deref() == Some(PRODUCTION_CLASSIFICATION_VERSION) {
            return transaction.commit();
        }
        let concept_version: Option<String> = transaction
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                [CONCEPT_NORMALIZATION_META_KEY],
                |row| row.get(0),
            )
            .optional()?;
        {
            let mut paths = transaction
                .prepare("SELECT path FROM files UNION SELECT file_path FROM symbols ORDER BY 1")?;
            let mut rows = paths.query([])?;
            let mut files = transaction.prepare_cached(
                "UPDATE files SET production=?2 WHERE path=?1 AND production<>?2",
            )?;
            let mut symbols = transaction.prepare_cached(
                "UPDATE symbols SET production=?2 WHERE file_path=?1 AND production<>?2",
            )?;
            while let Some(row) = rows.next()? {
                if self.work_interrupted() {
                    return Err(Self::interrupted_error());
                }
                let path: String = row.get(0)?;
                let production = is_production_path(&path);
                files.execute(params![path, production])?;
                symbols.execute(params![path, production])?;
            }
        }
        // Symbol UPDATE triggers mark concepts dirty. Path flags do not alter
        // their text, so preserve the exact prior state, never upgrade it.
        if let Some(version) = concept_version {
            transaction.execute(
                "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![CONCEPT_NORMALIZATION_META_KEY, version],
            )?;
        } else {
            transaction.execute(
                "DELETE FROM meta WHERE key=?1",
                [CONCEPT_NORMALIZATION_META_KEY],
            )?;
        }
        transaction.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![PRODUCTION_CLASSIFICATION_META_KEY, PRODUCTION_CLASSIFICATION_VERSION],
        )?;
        transaction.commit()
    }

    fn concept_schema_objects_current_on(connection: &Connection) -> SqlResult<bool> {
        for (object_type, name, _) in concept_schema_contract() {
            if !concept_schema_object_current_on(connection, object_type, name)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn concept_schema_objects_current(&self) -> SqlResult<bool> {
        Self::concept_schema_objects_current_on(&self.conn)
    }

    pub(crate) fn ensure_concept_schema(&self) -> SqlResult<()> {
        if self.concept_schema_objects_current()? {
            return Ok(());
        }
        let virtual_table_sql = schema_object_sql(&self.conn, "table", "symbol_concepts_fts")?;
        let virtual_table_uses_fts5 = virtual_table_sql.as_deref().is_some_and(|sql| {
            let normalized = normalized_schema_sql(sql);
            normalized.starts_with("createvirtualtable") && normalized.contains("usingfts5(")
        });
        let tx = self.conn.unchecked_transaction()?;
        if virtual_table_uses_fts5 {
            // SQLite cannot drop an FTS5 virtual table from a newly opened
            // connection when a generated shadow table is absent or malformed.
            // Retire wrong-type/wrong-DDL collisions, then recreate only the
            // disposable minimum needed for the constructor. This same
            // transaction drops and rebuilds the complete corpus.
            for shadow in CONCEPT_SHADOW_NAMES {
                if !concept_schema_object_current_on(&tx, "table", shadow)? {
                    retire_schema_object_name(&tx, shadow)?;
                }
            }
            tx.execute_batch(CONCEPT_SHADOW_REPAIR_SQL)?;
            #[cfg(test)]
            if FAIL_CONCEPT_SCHEMA_AFTER_SHADOW_REPAIR.with(Cell::get) {
                return Err(rusqlite::Error::InvalidQuery);
            }
        } else {
            // A damaged schema can lose or replace only the virtual-table row
            // while generated shadows remain. Every name is private derived
            // state, so retire any table/view/index collision before rebuild.
            retire_schema_object_name(&tx, "symbol_concepts_fts")?;
            for shadow in CONCEPT_SHADOW_NAMES {
                retire_schema_object_name(&tx, shadow)?;
            }
        }
        for trigger in CONCEPT_TRIGGER_NAMES {
            retire_schema_object_name(&tx, trigger)?;
        }
        retire_schema_object_name(&tx, "symbol_concepts_fts")?;
        for shadow in CONCEPT_SHADOW_NAMES {
            retire_schema_object_name(&tx, shadow)?;
        }
        retire_schema_object_name(&tx, "concept_documentation_file_stats")?;
        retire_schema_object_name(&tx, "symbol_concepts")?;
        tx.execute_batch(CONCEPT_SCHEMA_DDL)?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![CONCEPT_NORMALIZATION_META_KEY, CONCEPT_CONTRACT_DIRTY],
        )?;
        tx.commit()?;
        if !self.concept_schema_objects_current()? {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(())
    }

    fn semantic_tables_exist(&self) -> SqlResult<bool> {
        self.conn
            .query_row(
                "SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'semantic_sources'",
                [],
                |_| Ok(true),
            )
            .optional()
            .map(|value| value.unwrap_or(false))
    }

    fn semantic_repository_verified_column_exists(&self) -> SqlResult<bool> {
        self.conn
            .query_row(
                "SELECT 1 FROM pragma_table_info('semantic_sources')
                 WHERE name = 'repository_verified'",
                [],
                |_| Ok(true),
            )
            .optional()
            .map(|value| value.unwrap_or(false))
    }

    /// Metadata for the currently imported compiler-resolved overlay.
    /// `None` is the normal Tree-sitter-only state, including a v7 database
    /// created by an older binary before the additive semantic tables existed.
    pub fn semantic_source(&self) -> SqlResult<Option<SemanticSource>> {
        if !self.semantic_tables_exist()? {
            return Ok(None);
        }
        let repository_verified = if self.semantic_repository_verified_column_exists()? {
            "repository_verified"
        } else {
            "0 AS repository_verified"
        };
        self.conn
            .query_row(
                &format!(
                    "SELECT tool_name, tool_version, project_root, artifact_path,
                        artifact_sha256, imported_at, document_count,
                        definition_count, edge_count, text_verified_documents,
                        {repository_verified}
                     FROM semantic_sources WHERE id = 1"
                ),
                [],
                |row| {
                    let documents = row.get::<_, u32>(6)?;
                    let text_verified_documents = row.get::<_, u32>(9)?;
                    Ok(SemanticSource {
                        format: "scip",
                        tool_name: row.get(0)?,
                        tool_version: row.get(1)?,
                        project_root: row.get(2)?,
                        artifact_path: row.get(3)?,
                        artifact_sha256: row.get(4)?,
                        imported_at: row.get(5)?,
                        documents,
                        definitions: row.get(7)?,
                        edges: row.get(8)?,
                        text_verified_documents,
                        repository_verified: row.get(10)?,
                        revision_verified: documents > 0 && documents == text_verified_documents,
                    })
                },
            )
            .optional()
    }

    /// Atomically replace the entire SCIP snapshot after it has been decoded
    /// and validated in memory. Any parse/path/range error therefore leaves the
    /// previous known-good overlay intact.
    pub(crate) fn replace_semantic_overlay(&self, batch: &SemanticImportBatch) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM semantic_sources", [])?;
        tx.execute(
            "INSERT INTO semantic_sources(
                id, tool_name, tool_version, project_root, artifact_path,
                artifact_sha256, imported_at, document_count, definition_count,
                edge_count, text_verified_documents, repository_verified
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                batch.source.tool_name,
                batch.source.tool_version,
                batch.source.project_root,
                batch.source.artifact_path,
                batch.source.artifact_sha256,
                batch.source.imported_at,
                batch.source.documents,
                batch.source.definitions,
                batch.source.edges,
                batch.source.text_verified_documents,
                batch.source.repository_verified,
            ],
        )?;
        {
            let mut statement = tx.prepare(
                "INSERT INTO semantic_documents(
                    path, source_id, language, position_encoding,
                    content_sha256, source_text_verified
                 ) VALUES (?1, 1, ?2, ?3, ?4, ?5)",
            )?;
            for document in &batch.documents {
                statement.execute(params![
                    document.path,
                    document.language,
                    document.position_encoding,
                    document.content_sha256,
                    document.source_text_verified,
                ])?;
            }
        }
        {
            let mut statement = tx.prepare(
                "INSERT INTO semantic_definitions(
                    source_id, symbol, display_name, kind, file_path, line,
                    character, end_line, end_character
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for definition in &batch.definitions {
                statement.execute(params![
                    definition.symbol,
                    definition.display_name,
                    definition.kind,
                    definition.file,
                    definition.line,
                    definition.character,
                    definition.end_line,
                    definition.end_character,
                ])?;
            }
        }
        {
            let mut statement = tx.prepare(
                "INSERT OR IGNORE INTO semantic_edges(
                    source_id, from_symbol, from_display_name, from_file,
                    from_line, from_character, occurrence_line,
                    occurrence_character, to_symbol, to_display_name,
                    to_file, to_line, to_character, kind
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            for edge in &batch.edges {
                statement.execute(params![
                    edge.from_symbol,
                    edge.from_display_name,
                    edge.from_file,
                    edge.from_line,
                    edge.from_character,
                    edge.occurrence_line,
                    edge.occurrence_character,
                    edge.to_symbol,
                    edge.to_display_name,
                    edge.to_file,
                    edge.to_line,
                    edge.to_character,
                    edge.kind,
                ])?;
            }
        }
        tx.commit()
    }

    pub(crate) fn semantic_definitions(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> SqlResult<(Vec<SemanticDefinition>, bool)> {
        if !self.semantic_tables_exist()? {
            return Ok((Vec::new(), false));
        }
        let limit = limit.clamp(1, 5_000);
        let mut sql = String::from(
            "SELECT symbol, display_name, kind, file_path, line, character,
                    end_line, end_character
             FROM semantic_definitions",
        );
        let mut values = Vec::<SqlValue>::new();
        if let Some(query) = query {
            sql.push_str(" WHERE instr(lower(symbol || ' ' || display_name), lower(?)) > 0");
            values.push(query.to_string().into());
        }
        sql.push_str(" ORDER BY file_path, line, character, symbol LIMIT ?");
        values.push(
            i64::try_from(limit.saturating_add(1))
                .unwrap_or(i64::MAX)
                .into(),
        );
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok(SemanticDefinition {
                symbol: row.get(0)?,
                display_name: row.get(1)?,
                kind: row.get(2)?,
                file: row.get(3)?,
                line: row.get(4)?,
                character: row.get(5)?,
                end_line: row.get(6)?,
                end_character: row.get(7)?,
                provenance: "scip",
                confidence: "high",
            })
        })?;
        let mut items = rows.collect::<SqlResult<Vec<_>>>()?;
        let truncated = items.len() > limit;
        items.truncate(limit);
        Ok((items, truncated))
    }

    pub(crate) fn semantic_edges(
        &self,
        query: Option<&str>,
        relevant_paths: &[String],
        limit: usize,
    ) -> SqlResult<(Vec<SemanticEdge>, bool)> {
        if !self.semantic_tables_exist()? {
            return Ok((Vec::new(), false));
        }
        let limit = limit.clamp(1, 10_000);
        let relevant_paths = relevant_paths.iter().take(2_000).collect::<Vec<_>>();
        let mut values = Vec::<SqlValue>::new();
        let mut sql = String::new();
        if !relevant_paths.is_empty() {
            sql.push_str("WITH relevant(path) AS (VALUES ");
            for (index, path) in relevant_paths.iter().enumerate() {
                if index > 0 {
                    sql.push(',');
                }
                sql.push_str("(?)");
                values.push((*path).clone().into());
            }
            sql.push_str(") ");
        }
        sql.push_str(
            "SELECT from_symbol, from_display_name, from_file, from_line,
                    from_character, occurrence_line, occurrence_character,
                    to_symbol, to_display_name, to_file, to_line, to_character, kind
             FROM semantic_edges",
        );
        let mut predicates = Vec::new();
        if !relevant_paths.is_empty() {
            predicates.push(
                "(from_file IN (SELECT path FROM relevant)
                  AND to_file IN (SELECT path FROM relevant))",
            );
        }
        if let Some(query) = query {
            predicates.push(
                "instr(lower(
                    coalesce(from_symbol, '') || ' ' ||
                    coalesce(from_display_name, '') || ' ' ||
                    to_symbol || ' ' || to_display_name
                 ), lower(?)) > 0",
            );
            values.push(query.to_string().into());
        }
        if !predicates.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&predicates.join(" AND "));
        }
        sql.push_str(" ORDER BY from_file, from_line, from_character, to_symbol, kind LIMIT ?");
        values.push(
            i64::try_from(limit.saturating_add(1))
                .unwrap_or(i64::MAX)
                .into(),
        );
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok(SemanticEdge {
                from_symbol: row.get(0)?,
                from_display_name: row.get(1)?,
                from_file: row.get(2)?,
                from_line: row.get(3)?,
                from_character: row.get(4)?,
                occurrence_line: row.get(5)?,
                occurrence_character: row.get(6)?,
                to_symbol: row.get(7)?,
                to_display_name: row.get(8)?,
                to_file: row.get(9)?,
                to_line: row.get(10)?,
                to_character: row.get(11)?,
                kind: row.get(12)?,
                provenance: "scip",
                confidence: "high",
            })
        })?;
        let mut items = rows.collect::<SqlResult<Vec<_>>>()?;
        let truncated = items.len() > limit;
        items.truncate(limit);
        Ok((items, truncated))
    }

    pub(crate) fn semantic_document_hashes(
        &self,
        paths: &[String],
    ) -> SqlResult<HashMap<String, String>> {
        if !self.semantic_tables_exist()? || paths.is_empty() {
            return Ok(HashMap::new());
        }
        let mut hashes = HashMap::new();
        for chunk in paths.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT path, content_sha256 FROM semantic_documents
                 WHERE path IN ({placeholders})"
            );
            let values = chunk
                .iter()
                .map(|path| SqlValue::from((*path).clone()))
                .collect::<Vec<_>>();
            let mut statement = self.conn.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (path, digest) = row?;
                hashes.insert(path, digest);
            }
        }
        Ok(hashes)
    }

    fn fact_tables_exist(&self) -> SqlResult<bool> {
        self.conn
            .query_row(
                "SELECT 1 FROM sqlite_master
                 WHERE type = 'table' AND name = 'fact_sources'",
                [],
                |_| Ok(true),
            )
            .optional()
            .map(|value| value.unwrap_or(false))
    }

    pub(crate) fn fact_source_exists(&self, producer: &str, dataset: &str) -> SqlResult<bool> {
        if !self.fact_tables_exist()? {
            return Ok(false);
        }
        self.conn
            .query_row(
                "SELECT 1 FROM fact_sources
                 WHERE producer_name = ?1 AND dataset = ?2",
                params![producer, dataset],
                |_| Ok(true),
            )
            .optional()
            .map(|value| value.unwrap_or(false))
    }

    /// Replace exactly one producer dataset after the facts module has fully
    /// validated the manifest in memory. A failed insert rolls back to the
    /// previous known-good dataset.
    pub(crate) fn replace_fact_dataset(&self, batch: &FactImportBatch) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        for file in &batch.files {
            let indexed = tx
                .query_row(
                    "SELECT content_sha256 FROM files WHERE path = ?1",
                    params![file.path],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            if indexed.as_deref().filter(|value| !value.is_empty()) != Some(file.sha256.as_str()) {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        tx.execute(
            "DELETE FROM fact_sources WHERE producer_name = ?1 AND dataset = ?2",
            params![batch.source.producer_name, batch.source.dataset],
        )?;
        tx.execute(
            "INSERT INTO fact_sources(
                api_version, producer_name, producer_version, dataset,
                provenance_kind, capabilities, repository_identity, revision,
                manifest_sha256, manifest_bytes, signature_status,
                signing_key_id, signature_sha256, signature_bytes,
                signing_public_key, signature_value, signed_manifest_digest,
                imported_at, file_count,
                annotation_count, relationship_count
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            params![
                batch.source.api_version,
                batch.source.producer_name,
                batch.source.producer_version,
                batch.source.dataset,
                batch.source.provenance_kind,
                batch.source.capabilities,
                batch.source.repository_identity,
                batch.source.revision,
                batch.source.manifest_sha256,
                i64::try_from(batch.source.manifest_bytes).unwrap_or(i64::MAX),
                batch.source.signature_status,
                batch.source.signing_key_id,
                batch.source.signature_sha256,
                batch.source
                    .signature_bytes
                    .and_then(|value| i64::try_from(value).ok()),
                batch.source.signing_public_key,
                batch.source.signature_value,
                batch.source.signed_manifest_digest,
                batch.source.imported_at,
                batch.source.file_count,
                batch.source.annotation_count,
                batch.source.relationship_count,
            ],
        )?;
        let source_id = tx.last_insert_rowid();
        {
            let mut statement = tx.prepare(
                "INSERT INTO fact_files(source_id, path, sha256, bytes)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for file in &batch.files {
                statement.execute(params![
                    source_id,
                    file.path,
                    file.sha256,
                    i64::try_from(file.bytes).unwrap_or(i64::MAX),
                ])?;
            }
        }
        {
            let mut statement = tx.prepare(
                "INSERT INTO fact_artifacts(source_id, artifact_id, path, sha256, bytes)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for artifact in &batch.artifacts {
                statement.execute(params![
                    source_id,
                    artifact.id,
                    artifact.path,
                    artifact.sha256,
                    i64::try_from(artifact.bytes).unwrap_or(i64::MAX),
                ])?;
            }
        }
        {
            let mut statement = tx.prepare(
                "INSERT INTO fact_annotations(
                    source_id, fact_id, path, line, column_no, end_line,
                    end_column, severity, category, title, message
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for fact in &batch.annotations {
                statement.execute(params![
                    source_id,
                    fact.fact_id,
                    fact.path,
                    fact.line,
                    fact.column,
                    fact.end_line,
                    fact.end_column,
                    fact.severity,
                    fact.category,
                    fact.title,
                    fact.message,
                ])?;
            }
        }
        {
            let mut statement = tx.prepare(
                "INSERT INTO fact_relationships(
                    source_id, fact_id, relation, from_path, from_line,
                    from_column, to_path, to_line, to_column, confidence, label
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for fact in &batch.relationships {
                statement.execute(params![
                    source_id,
                    fact.fact_id,
                    fact.relation,
                    fact.from_path,
                    fact.from_line,
                    fact.from_column,
                    fact.to_path,
                    fact.to_line,
                    fact.to_column,
                    fact.confidence,
                    fact.label,
                ])?;
            }
        }
        tx.commit()
    }

    pub(crate) fn fact_sources(&self, limit: usize) -> SqlResult<Vec<FactSourceRecord>> {
        if !self.fact_tables_exist()? {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 1_000);
        let signature_columns = self
            .conn
            .prepare("SELECT signature_status FROM fact_sources LIMIT 0")
            .is_ok();
        let sql = if signature_columns {
            "SELECT id, api_version, producer_name, producer_version, dataset,
                    provenance_kind, capabilities, repository_identity, revision,
                    manifest_sha256, manifest_bytes, signature_status,
                    signing_key_id, signature_sha256, signature_bytes,
                    signing_public_key, signature_value, signed_manifest_digest,
                    imported_at, file_count,
                    annotation_count, relationship_count
             FROM fact_sources
             ORDER BY producer_name, dataset
             LIMIT ?1"
        } else {
            "SELECT id, api_version, producer_name, producer_version, dataset,
                    provenance_kind, capabilities, repository_identity, revision,
                    manifest_sha256, manifest_bytes, 'unsigned', NULL, NULL, NULL,
                    NULL, NULL, NULL, imported_at, file_count, annotation_count, relationship_count
             FROM fact_sources
             ORDER BY producer_name, dataset
             LIMIT ?1"
        };
        let mut statement = self.conn.prepare(sql)?;
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok(FactSourceRecord {
                id: row.get(0)?,
                api_version: row.get(1)?,
                producer_name: row.get(2)?,
                producer_version: row.get(3)?,
                dataset: row.get(4)?,
                provenance_kind: row.get(5)?,
                capabilities: row.get(6)?,
                repository_identity: row.get(7)?,
                revision: row.get(8)?,
                manifest_sha256: row.get(9)?,
                manifest_bytes: row_u64(row, 10)?,
                signature_status: row.get(11)?,
                signing_key_id: row.get(12)?,
                signature_sha256: row.get(13)?,
                signature_bytes: row
                    .get::<_, Option<i64>>(14)?
                    .and_then(|value| value.try_into().ok()),
                signing_public_key: row.get(15)?,
                signature_value: row.get(16)?,
                signed_manifest_digest: row.get(17)?,
                imported_at: row.get(18)?,
                file_count: row.get(19)?,
                annotation_count: row.get(20)?,
                relationship_count: row.get(21)?,
            })
        })?;
        rows.collect()
    }

    pub(crate) fn fact_files(
        &self,
        source_id: i64,
        limit: usize,
    ) -> SqlResult<Vec<FactFileRecord>> {
        if !self.fact_tables_exist()? {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare(
            "SELECT path, sha256, bytes FROM fact_files
             WHERE source_id = ?1 ORDER BY path LIMIT ?2",
        )?;
        let rows =
            statement.query_map(params![source_id, limit.clamp(1, 20_000) as i64], |row| {
                Ok(FactFileRecord {
                    path: row.get(0)?,
                    sha256: row.get(1)?,
                    bytes: row_u64(row, 2)?,
                })
            })?;
        rows.collect()
    }

    pub(crate) fn fact_artifacts(
        &self,
        source_ids: &[i64],
        limit: usize,
    ) -> SqlResult<(Vec<FactArtifact>, bool)> {
        if !self.fact_tables_exist()? || source_ids.is_empty() {
            return Ok((Vec::new(), false));
        }
        let limit = limit.clamp(1, 1_000);
        let mut values = Vec::<SqlValue>::new();
        let predicate = Self::fact_source_filter_sql(source_ids, &mut values);
        let sql = format!(
            "SELECT fs.producer_name, fs.dataset, fa.artifact_id, fa.path,
                    fa.sha256, fa.bytes
             FROM fact_artifacts fa
             JOIN fact_sources fs ON fs.id = fa.source_id
             WHERE {predicate}
             ORDER BY fs.producer_name, fs.dataset, fa.artifact_id
             LIMIT ?"
        );
        values.push((limit.saturating_add(1) as i64).into());
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let producer: String = row.get(0)?;
            let dataset: String = row.get(1)?;
            Ok(FactArtifact {
                source_id: source_public_id(&producer, &dataset),
                id: row.get(2)?,
                path: row.get(3)?,
                sha256: row.get(4)?,
                bytes: row_u64(row, 5)?,
            })
        })?;
        let mut items = rows.collect::<SqlResult<Vec<_>>>()?;
        let truncated = items.len() > limit;
        items.truncate(limit);
        Ok((items, truncated))
    }

    fn fact_source_filter_sql(source_ids: &[i64], values: &mut Vec<SqlValue>) -> String {
        let placeholders = std::iter::repeat_n("?", source_ids.len())
            .collect::<Vec<_>>()
            .join(",");
        values.extend(source_ids.iter().copied().map(SqlValue::Integer));
        format!("source_id IN ({placeholders})")
    }

    fn fact_path_filter_sql(
        filter: &FactQueryFilter,
        path_columns: &[&str],
        values: &mut Vec<SqlValue>,
    ) -> Option<String> {
        match filter {
            FactQueryFilter::Scope(scope) if scope == "." => None,
            FactQueryFilter::Scope(scope) => {
                let predicates = path_columns
                    .iter()
                    .map(|column| {
                        values.push(scope.clone().into());
                        values.push(scope.clone().into());
                        values.push(scope.clone().into());
                        format!("({column} = ? OR substr({column}, 1, length(?) + 1) = ? || '/')")
                    })
                    .collect::<Vec<_>>();
                Some(format!("({})", predicates.join(" OR ")))
            }
            FactQueryFilter::Paths(paths) if paths.is_empty() => Some("0 = 1".into()),
            FactQueryFilter::Paths(paths) => {
                let placeholders = std::iter::repeat_n("?", paths.len())
                    .collect::<Vec<_>>()
                    .join(",");
                let predicates = path_columns
                    .iter()
                    .map(|column| {
                        values.extend(paths.iter().cloned().map(SqlValue::Text));
                        format!("{column} IN ({placeholders})")
                    })
                    .collect::<Vec<_>>();
                let joiner = if path_columns.len() > 1 {
                    " AND "
                } else {
                    " OR "
                };
                Some(format!("({})", predicates.join(joiner)))
            }
        }
    }

    pub(crate) fn fact_annotations(
        &self,
        source_ids: &[i64],
        filter: &FactQueryFilter,
        limit: usize,
    ) -> SqlResult<(Vec<FactAnnotation>, bool)> {
        if !self.fact_tables_exist()? || source_ids.is_empty() {
            return Ok((Vec::new(), false));
        }
        let limit = limit.clamp(1, 10_000);
        let mut values = Vec::<SqlValue>::new();
        let mut predicates = vec![Self::fact_source_filter_sql(source_ids, &mut values)];
        if let Some(predicate) = Self::fact_path_filter_sql(filter, &["fa.path"], &mut values) {
            predicates.push(predicate);
        }
        let sql = format!(
            "SELECT fs.producer_name, fs.dataset, fa.fact_id, fa.path, fa.line,
                    fa.column_no, fa.end_line, fa.end_column, fa.severity,
                    fa.category, fa.title, fa.message
             FROM fact_annotations fa
             JOIN fact_sources fs ON fs.id = fa.source_id
             WHERE {}
             ORDER BY CASE fa.severity WHEN 'error' THEN 0 WHEN 'warning' THEN 1 ELSE 2 END,
                      fa.path, fa.line, fa.fact_id, fs.producer_name, fs.dataset
             LIMIT ?",
            predicates.join(" AND ")
        );
        values.push((limit.saturating_add(1) as i64).into());
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let producer: String = row.get(0)?;
            let dataset: String = row.get(1)?;
            Ok(FactAnnotation {
                source_id: source_public_id(&producer, &dataset),
                fact_id: row.get(2)?,
                path: row.get(3)?,
                line: row.get(4)?,
                column: row.get(5)?,
                end_line: row.get(6)?,
                end_column: row.get(7)?,
                severity: row.get(8)?,
                category: row.get(9)?,
                title: row.get(10)?,
                message: row.get(11)?,
            })
        })?;
        let mut items = rows.collect::<SqlResult<Vec<_>>>()?;
        let truncated = items.len() > limit;
        items.truncate(limit);
        Ok((items, truncated))
    }

    pub(crate) fn fact_relationships(
        &self,
        source_ids: &[i64],
        filter: &FactQueryFilter,
        limit: usize,
    ) -> SqlResult<(Vec<FactRelationship>, bool)> {
        if !self.fact_tables_exist()? || source_ids.is_empty() {
            return Ok((Vec::new(), false));
        }
        let limit = limit.clamp(1, 10_000);
        let mut values = Vec::<SqlValue>::new();
        let mut predicates = vec![Self::fact_source_filter_sql(source_ids, &mut values)];
        if let Some(predicate) =
            Self::fact_path_filter_sql(filter, &["fr.from_path", "fr.to_path"], &mut values)
        {
            predicates.push(predicate);
        }
        let sql = format!(
            "SELECT fs.producer_name, fs.dataset, fr.fact_id, fr.relation,
                    fr.from_path, fr.from_line, fr.from_column, fr.to_path,
                    fr.to_line, fr.to_column, fr.confidence, fr.label
             FROM fact_relationships fr
             JOIN fact_sources fs ON fs.id = fr.source_id
             WHERE {}
             ORDER BY fr.from_path, fr.from_line, fr.to_path, fr.to_line,
                      fr.fact_id, fs.producer_name, fs.dataset
             LIMIT ?",
            predicates.join(" AND ")
        );
        values.push((limit.saturating_add(1) as i64).into());
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let producer: String = row.get(0)?;
            let dataset: String = row.get(1)?;
            Ok(FactRelationship {
                source_id: source_public_id(&producer, &dataset),
                fact_id: row.get(2)?,
                relation: row.get(3)?,
                from_path: row.get(4)?,
                from_line: row.get(5)?,
                from_column: row.get(6)?,
                to_path: row.get(7)?,
                to_line: row.get(8)?,
                to_column: row.get(9)?,
                confidence: row.get(10)?,
                label: row.get(11)?,
            })
        })?;
        let mut items = rows.collect::<SqlResult<Vec<_>>>()?;
        let truncated = items.len() > limit;
        items.truncate(limit);
        Ok((items, truncated))
    }

    /// Annotations plus relationships each source has in the filter's scope,
    /// keyed by public source ID. Uses the same predicates as
    /// `fact_annotations` and `fact_relationships`, so it counts exactly what
    /// those queries could return without a limit.
    pub(crate) fn fact_counts_in_scope(
        &self,
        source_ids: &[i64],
        filter: &FactQueryFilter,
    ) -> SqlResult<HashMap<String, u32>> {
        let mut counts = HashMap::new();
        if !self.fact_tables_exist()? || source_ids.is_empty() {
            return Ok(counts);
        }
        for (table, alias, columns) in [
            ("fact_annotations", "fa", &["fa.path"][..]),
            (
                "fact_relationships",
                "fr",
                &["fr.from_path", "fr.to_path"][..],
            ),
        ] {
            let mut values = Vec::<SqlValue>::new();
            let mut predicates = vec![Self::fact_source_filter_sql(source_ids, &mut values)];
            if let Some(predicate) = Self::fact_path_filter_sql(filter, columns, &mut values) {
                predicates.push(predicate);
            }
            let sql = format!(
                "SELECT fs.producer_name, fs.dataset, COUNT(*)
                 FROM {table} {alias}
                 JOIN fact_sources fs ON fs.id = {alias}.source_id
                 WHERE {}
                 GROUP BY {alias}.source_id",
                predicates.join(" AND ")
            );
            let mut statement = self.conn.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
                let producer: String = row.get(0)?;
                let dataset: String = row.get(1)?;
                let count: i64 = row.get(2)?;
                Ok((source_public_id(&producer, &dataset), count))
            })?;
            for row in rows {
                let (source, count) = row?;
                let count = u32::try_from(count).unwrap_or(u32::MAX);
                counts
                    .entry(source)
                    .and_modify(|total: &mut u32| *total = total.saturating_add(count))
                    .or_insert(count);
            }
        }
        Ok(counts)
    }

    /// Wipe everything related to a single file before re-indexing it.
    /// Foreign keys CASCADE delete edges + child symbols.
    pub fn purge_file(&self, file_path: &str) -> SqlResult<()> {
        let result = (|| {
            let tx = self.conn.unchecked_transaction()?;
            let restore_contract = Self::incremental_concept_contract_current_on(&tx)?;
            note_file_row_write_on(&tx, file_path)?;
            tx.execute(
                "DELETE FROM symbols WHERE file_path = ?1",
                params![file_path],
            )?;
            tx.execute("DELETE FROM files WHERE path = ?1", params![file_path])?;
            if restore_contract && Self::concept_schema_objects_current_on(&tx)? {
                update_concept_documentation_meta_on(&tx)?;
            }
            if restore_contract {
                Self::set_concept_contract_current(&tx)?;
            }
            tx.commit()
        })();
        if result.is_err() {
            // A failing delete trigger rolls its dirty-marker write back with the
            // file transaction. Persist the marker separately so a later file
            // commit cannot make an unpurged path queryable as current.
            let _ = self.mark_concept_contract_dirty();
        }
        result
    }

    /// Commit a parsed file's symbols and edges in a single transaction.
    /// Hot path during indexing — keep it batched.
    pub fn commit_file(&mut self, pending: PendingFile) -> SqlResult<()> {
        let corpus = if concept_documentation_language_supported(&pending.language) {
            None
        } else {
            Some(PendingConceptCorpus::default())
        };
        let result = self.commit_file_inner(pending, corpus, |_| Ok(()));
        if result.is_err() {
            let _ = self.mark_concept_contract_dirty();
        }
        result
    }

    /// Commit a parsed file with its concept documents. `also` runs in the
    /// same transaction, and when it fails the file is not written.
    pub(crate) fn commit_file_with_concepts_and(
        &mut self,
        pending: PendingFile,
        corpus: PendingConceptCorpus,
        also: impl FnOnce(&Connection) -> SqlResult<()>,
    ) -> SqlResult<()> {
        if corpus.language_supported != concept_documentation_language_supported(&pending.language)
        {
            return Err(rusqlite::Error::InvalidParameterName(
                "concept documentation language support mismatch".to_string(),
            ));
        }
        let result = self.commit_file_inner(pending, Some(corpus), also);
        if result.is_err() {
            let _ = self.mark_concept_contract_dirty();
        }
        result
    }

    fn commit_file_inner(
        &mut self,
        pending: PendingFile,
        corpus: Option<PendingConceptCorpus>,
        also: impl FnOnce(&Connection) -> SqlResult<()>,
    ) -> SqlResult<()> {
        let mut documentation_by_symbol = vec![None; pending.symbols.len()];
        if let Some(corpus) = corpus.as_ref() {
            for document in &corpus.documents {
                if document.symbol_index >= documentation_by_symbol.len()
                    || documentation_by_symbol[document.symbol_index].is_some()
                    || !valid_documentation_search(&document.documentation_search)
                {
                    return Err(rusqlite::Error::InvalidParameterName(
                        "invalid normalized concept documentation".to_string(),
                    ));
                }
                documentation_by_symbol[document.symbol_index] =
                    Some(document.documentation_search.as_str());
            }
        }

        let tx = self.conn.transaction()?;
        let restore_contract = Self::incremental_concept_contract_current_on(&tx)?;
        let restore_production = Self::production_classification_current_on(&tx)?;

        note_file_row_write_on(&tx, &pending.path)?;
        // Purge any existing data for this file.
        tx.execute(
            "DELETE FROM symbols WHERE file_path = ?1",
            params![&pending.path],
        )?;
        tx.execute("DELETE FROM files WHERE path = ?1", params![&pending.path])?;

        // Insert symbols, remembering each rowid.
        let language = if pending.language.is_empty() {
            None
        } else {
            Some(pending.language.as_str())
        };
        let production = is_production_path(&pending.path);
        let mut symbol_ids: Vec<i64> = Vec::with_capacity(pending.symbols.len());
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end, signature, parent_id, language, decorators, production)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for (symbol_index, s) in pending.symbols.iter().enumerate() {
                let parent_id = s.parent_index.map(|i| symbol_ids[i]);
                stmt.execute(params![
                    s.name,
                    s.kind,
                    &pending.path,
                    s.line_start,
                    s.line_end,
                    s.signature,
                    parent_id,
                    language,
                    s.decorators,
                    production
                ])?;
                let symbol_id = tx.last_insert_rowid();
                insert_concept_document(
                    &tx,
                    symbol_id,
                    &s.name,
                    &pending.path,
                    s.signature.as_deref(),
                    documentation_by_symbol[symbol_index].unwrap_or_default(),
                )?;
                symbol_ids.push(symbol_id);
            }
        }

        // Insert edges (to_id left NULL — resolved by name/type during queries).
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO edges(from_id, to_id, to_name, to_path, to_type, target_kind, kind, line)
                 VALUES (?1, NULL, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for e in &pending.edges {
                let from_id = symbol_ids[e.from_index];
                stmt.execute(params![
                    from_id,
                    e.to_name,
                    e.to_path,
                    e.to_type,
                    e.target_kind,
                    e.kind,
                    e.line
                ])?;
            }
        }

        // Stamp the file.
        let fingerprint = crate::fingerprint::compute_structural_fingerprint(&pending);
        tx.execute(
            "INSERT INTO files(path, indexed_at, symbol_count, structural_fingerprint, content_sha256, production) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &pending.path,
                pending.mtime,
                pending.symbols.len() as u32,
                &fingerprint,
                &pending.content_sha256,
                production
            ],
        )?;

        if let Some(corpus) = corpus.as_ref() {
            tx.execute(
                "INSERT INTO concept_documentation_file_stats(
                     path, language_supported, indexed_documents,
                     secret_omitted, size_omitted
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    &pending.path,
                    i64::from(corpus.language_supported),
                    corpus.documents.len() as u32,
                    corpus.secret_omitted,
                    corpus.size_omitted
                ],
            )?;
            if restore_contract {
                update_concept_documentation_meta_on(&tx)?;
            }
        }

        if restore_contract && corpus.is_some() {
            Self::set_concept_contract_current(&tx)?;
        }
        if restore_production {
            Self::set_production_classification_current(&tx)?;
        }
        also(&tx)?;
        tx.commit()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_symbol(
        &self,
        name: &str,
        kind: &str,
        file_path: &str,
        line_start: u32,
        line_end: u32,
        signature: Option<&str>,
        parent_id: Option<i64>,
    ) -> SqlResult<i64> {
        let sequence = INSERT_SYMBOL_SAVEPOINT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let savepoint = format!("mmcg_insert_symbol_{sequence}");
        self.conn.execute_batch(&format!("SAVEPOINT {savepoint}"))?;
        let result = (|| {
            let restore_contract = Self::incremental_concept_contract_current_on(&self.conn)?;
            let restore_production = Self::production_classification_current_on(&self.conn)?;
            self.conn.execute(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end, signature, parent_id, production)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    name,
                    kind,
                    file_path,
                    line_start,
                    line_end,
                    signature,
                    parent_id,
                    is_production_path(file_path)
                ],
            )?;
            let symbol_id = self.conn.last_insert_rowid();
            insert_concept_document(&self.conn, symbol_id, name, file_path, signature, "")?;
            if restore_contract {
                Self::set_concept_contract_current(&self.conn)?;
            }
            if restore_production {
                Self::set_production_classification_current(&self.conn)?;
            }
            Ok(symbol_id)
        })();
        match result {
            Ok(symbol_id) => {
                if let Err(error) = self.conn.execute_batch(&format!("RELEASE {savepoint}")) {
                    let _ = self
                        .conn
                        .execute_batch(&format!("ROLLBACK TO {savepoint}; RELEASE {savepoint}"));
                    return Err(error);
                }
                Ok(symbol_id)
            }
            Err(error) => {
                let _ = self
                    .conn
                    .execute_batch(&format!("ROLLBACK TO {savepoint}; RELEASE {savepoint}"));
                Err(error)
            }
        }
    }

    pub fn insert_edge(
        &self,
        from_id: i64,
        to_id: Option<i64>,
        to_name: &str,
        kind: &str,
        line: u32,
    ) -> SqlResult<()> {
        self.conn.execute(
            "INSERT INTO edges(from_id, to_id, to_name, to_path, to_type, kind, line) VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5)",
            params![from_id, to_id, to_name, kind, line],
        )?;
        Ok(())
    }

    /// Same as [`Store::insert_edge`] but with an explicit `to_type` —
    /// `insert_edge` always inserts `to_type = NULL`, so tests that need a
    /// `Type::method()`-shaped edge (e.g. the equivalence property tests)
    /// need this instead of hand-building a `PendingFile`.
    #[cfg(test)]
    pub fn insert_edge_with_type(
        &self,
        from_id: i64,
        to_name: &str,
        to_type: Option<&str>,
        kind: &str,
        line: u32,
    ) -> SqlResult<()> {
        self.conn.execute(
            "INSERT INTO edges(from_id, to_id, to_name, to_path, to_type, kind, line) VALUES (?1, NULL, ?2, NULL, ?3, ?4, ?5)",
            params![from_id, to_name, to_type, kind, line],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn seed_files(
        &self,
        paths: impl IntoIterator<Item = String>,
        symbol_count: u32,
    ) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let mut insert = tx.prepare(
            "INSERT INTO files(path, indexed_at, symbol_count, production) VALUES (?1, 1, ?2, ?3)",
        )?;
        for path in paths {
            insert.execute(params![path, symbol_count, is_production_path(&path)])?;
        }
        drop(insert);
        tx.commit()
    }

    pub fn upsert_file(&self, path: &str, mtime: i64, symbol_count: u32) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        note_file_row_write_on(&tx, path)?;
        tx.execute(
            "INSERT INTO files(path, indexed_at, symbol_count, production) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(path) DO UPDATE SET indexed_at=?2, symbol_count=?3, production=?4",
            params![path, mtime, symbol_count, is_production_path(path)],
        )?;
        tx.commit()
    }

    pub fn file_mtime(&self, path: &str) -> SqlResult<Option<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT indexed_at FROM files WHERE path = ?1")?;
        let mut rows = stmt.query(params![path])?;
        rows.next()?.map(|r| r.get(0)).transpose()
    }

    pub(crate) fn file_mtimes_bounded(&self, cap: usize) -> SqlResult<Option<Vec<(String, i64)>>> {
        let fetch = cap.saturating_add(1).min(i64::MAX as usize) as i64;
        let mut statement = self
            .conn
            .prepare("SELECT path, indexed_at FROM files ORDER BY path LIMIT ?1")?;
        let rows = statement.query_map([fetch], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut entries = rows.collect::<SqlResult<Vec<_>>>()?;
        if entries.len() > cap {
            return Ok(None);
        }
        entries.shrink_to_fit();
        Ok(Some(entries))
    }

    /// Stored structural fingerprint for a file path, or `None` if never indexed.
    /// Files indexed before 0.28 return `Some("")` (column backfilled with `''`);
    /// callers should treat that as `first-seen`.
    pub fn file_fingerprint(&self, path: &str) -> SqlResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT structural_fingerprint FROM files WHERE path = ?1",
                params![path],
                |r| r.get(0),
            )
            .optional()
    }

    pub fn file_content_sha256(&self, path: &str) -> SqlResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT content_sha256 FROM files WHERE path = ?1",
                params![path],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> SqlResult<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn meta_value(&self, key: &str) -> SqlResult<Option<String>> {
        meta_value_on(&self.conn, key)
    }

    /// The commit the last complete index recorded, or `None` for an index
    /// built before the key existed, outside a Git repository, by a run that
    /// did not finish, with more than [`INDEXED_CHANGED_PATH_LIMIT`] listed
    /// paths, or with rows outside the list that an older binary changed.
    pub fn indexed_commit(&self) -> SqlResult<Option<IndexedCommit>> {
        indexed_commit_checked_on(&self.conn)
    }

    /// Record `bound` with the fingerprint of the rows as they are now.
    pub(crate) fn set_indexed_commit(&self, bound: &IndexedCommit) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let fingerprint = rows_fingerprint_on(&tx, &bound.changed_paths)?;
        write_recorded_commit_on(
            &tx,
            &RecordedCommit {
                bound: bound.clone(),
                fingerprint,
            },
        )?;
        tx.commit()
    }

    pub(crate) fn clear_indexed_commit(&self) -> SqlResult<()> {
        clear_indexed_commit_on(&self.conn)
    }

    pub fn extractor_contract_current(&self) -> SqlResult<bool> {
        Ok(self
            .meta_value(crate::indexer::EXTRACTOR_CONTRACT_META_KEY)?
            .as_deref()
            == Some(crate::indexer::EXTRACTOR_CONTRACT_VERSION))
    }

    pub fn concept_contract_current(&self) -> SqlResult<bool> {
        Ok(self.concept_schema_objects_current()?
            && self.meta_value(CONCEPT_NORMALIZATION_META_KEY)?.as_deref()
                == Some(CONCEPT_NORMALIZATION_VERSION))
    }

    fn incremental_concept_contract_current_on(connection: &Connection) -> SqlResult<bool> {
        if !Self::concept_schema_objects_current_on(connection)? {
            return Ok(false);
        }
        let extractor_contract = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [crate::indexer::EXTRACTOR_CONTRACT_META_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let concept_contract = connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [CONCEPT_NORMALIZATION_META_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(
            extractor_contract.as_deref() == Some(crate::indexer::EXTRACTOR_CONTRACT_VERSION)
                && concept_contract.as_deref() == Some(CONCEPT_NORMALIZATION_VERSION),
        )
    }

    pub(crate) fn mark_concept_contract_dirty(&self) -> SqlResult<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![CONCEPT_NORMALIZATION_META_KEY, CONCEPT_CONTRACT_DIRTY],
        )?;
        Ok(())
    }

    /// The insert triggers revoke the production stamp so that writes from
    /// older runtimes get reclassified. This runtime classifies every row it
    /// writes, so a write that started from a current stamp restores it and
    /// the next open stays read-only.
    fn production_classification_current_on(connection: &Connection) -> SqlResult<bool> {
        Ok(connection
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [PRODUCTION_CLASSIFICATION_META_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
            == Some(PRODUCTION_CLASSIFICATION_VERSION))
    }

    fn set_production_classification_current(connection: &Connection) -> SqlResult<()> {
        connection.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                PRODUCTION_CLASSIFICATION_META_KEY,
                PRODUCTION_CLASSIFICATION_VERSION
            ],
        )?;
        Ok(())
    }

    fn set_concept_contract_current(connection: &Connection) -> SqlResult<()> {
        connection.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![
                CONCEPT_NORMALIZATION_META_KEY,
                CONCEPT_NORMALIZATION_VERSION
            ],
        )?;
        Ok(())
    }

    pub(crate) fn finalize_index_contracts_current(&self) -> SqlResult<ConceptFinalizeStats> {
        self.ensure_concept_schema()?;
        // File writes revoke the stamp. Restoring it here keeps the next open
        // read-only, so a pinned index digest survives a server start.
        self.ensure_production_classification()?;
        let tx = self.conn.unchecked_transaction()?;
        let orphans_purged = tx.execute(
            "DELETE FROM symbol_concepts
             WHERE NOT EXISTS (
                 SELECT 1 FROM symbols WHERE symbols.id = symbol_concepts.symbol_id
             )",
            [],
        )?;
        let missing: i64 = tx.query_row(
            "SELECT COUNT(*)
             FROM symbols s
             LEFT JOIN symbol_concepts c ON c.symbol_id = s.id
             WHERE c.symbol_id IS NULL",
            [],
            |row| row.get(0),
        )?;
        if missing != 0 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                Some(format!(
                    "concept finalization found {missing} symbols without concept rows"
                )),
            ));
        }
        let missing_documentation_stats: i64 = tx.query_row(
            "SELECT COUNT(*)
             FROM files f
             LEFT JOIN concept_documentation_file_stats d ON d.path = f.path
             WHERE d.path IS NULL",
            [],
            |row| row.get(0),
        )?;
        let mismatched_documentation_counts: i64 = tx.query_row(
            "SELECT COUNT(*)
             FROM concept_documentation_file_stats d
             WHERE d.indexed_documents <> (
                 SELECT COUNT(*)
                 FROM symbols s
                 JOIN symbol_concepts c ON c.symbol_id = s.id
                 WHERE s.file_path = d.path AND c.documentation_search <> ''
             )",
            [],
            |row| row.get(0),
        )?;
        if missing_documentation_stats != 0 || mismatched_documentation_counts != 0 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                Some(format!(
                    "concept finalization found {missing_documentation_stats} files without documentation stats and {mismatched_documentation_counts} mismatched documentation counts"
                )),
            ));
        }
        tx.execute(
            "INSERT INTO symbol_concepts_fts(symbol_concepts_fts) VALUES ('rebuild')",
            [],
        )?;
        tx.execute(
            "INSERT INTO symbol_concepts_fts(symbol_concepts_fts, rank)
             VALUES ('integrity-check', 1)",
            [],
        )?;
        update_concept_documentation_meta_on(&tx)?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                crate::indexer::EXTRACTOR_CONTRACT_META_KEY,
                crate::indexer::EXTRACTOR_CONTRACT_VERSION
            ],
        )?;
        for key in [
            CONCEPT_NORMALIZATION_META_KEY,
            CONCEPT_NORMALIZATION_NEWEST_META_KEY,
        ] {
            set_meta_on(&tx, key, CONCEPT_NORMALIZATION_VERSION)?;
        }
        let rows: u32 =
            tx.query_row("SELECT COUNT(*) FROM symbol_concepts", [], |row| row.get(0))?;
        tx.commit()?;
        Ok(ConceptFinalizeStats {
            rows,
            orphans_purged: u32::try_from(orphans_purged).unwrap_or(u32::MAX),
        })
    }

    pub fn concept_count(&self) -> SqlResult<u32> {
        self.conn
            .query_row("SELECT COUNT(*) FROM symbol_concepts", [], |row| row.get(0))
    }

    pub(crate) fn concept_documentation_stats(&self) -> SqlResult<ConceptDocumentationStats> {
        concept_documentation_stats_on(&self.conn)
    }

    pub(crate) fn purge_orphan_concepts(&self) -> SqlResult<u32> {
        let changed = self.conn.execute(
            "DELETE FROM symbol_concepts
             WHERE NOT EXISTS (
                 SELECT 1 FROM symbols WHERE symbols.id = symbol_concepts.symbol_id
             )",
            [],
        )?;
        Ok(u32::try_from(changed).unwrap_or(u32::MAX))
    }

    /// Replace every page of this database with the pages of `source`, in
    /// one SQLite backup step. On this database that is one write
    /// transaction, so a reader sees the old or the new index, never a mix,
    /// and an interrupted copy leaves the old one.
    pub(crate) fn replace_from(&mut self, source: &Store) -> SqlResult<()> {
        let backup = rusqlite::backup::Backup::new(&source.conn, &mut self.conn)?;
        match backup.step(-1)? {
            rusqlite::backup::StepResult::Done => Ok(()),
            _ => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("the index copy did not finish in one step".into()),
            )),
        }
    }

    /// Make this store stop on the cancel and budget marker of `owner`, and
    /// set it there when its own budget runs out. A rebuild of the copy then
    /// answers the cancel of the request that started it, and the request
    /// sees why the rebuild stopped.
    pub(crate) fn share_interrupt_source(&mut self, owner: &Store) -> SqlResult<()> {
        self.interrupt_source = Arc::clone(&owner.interrupt_source);
        let handler = self.work_budget_handler();
        self.conn.progress_handler(1_000, Some(handler))
    }

    /// Stops this connection from growing the database file, as a full disk
    /// would.
    #[cfg(test)]
    pub(crate) fn cap_file_size_at_current(&self) -> SqlResult<()> {
        let pages: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))?;
        self.conn
            .query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))
    }

    pub fn data_version(&self) -> SqlResult<u64> {
        let value: i64 = self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        u64::try_from(value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })
    }

    /// Metadata token for the canonical source database and active WAL, used
    /// by long read-only analyses to reject a result assembled while an
    /// external watcher advanced the index.
    pub(crate) fn source_index_state(&self) -> SqlResult<IndexFileState> {
        index_file_state(&self.db_path)
    }

    /// Whether the canonical source database and WAL still match the exact
    /// state copied into this store's private read-only snapshot.
    pub(crate) fn source_snapshot_unchanged(&self) -> SqlResult<bool> {
        let Some(expected) = self.source_snapshot_state.as_ref() else {
            return Ok(true);
        };
        let current = index_file_state(&self.db_path)?;
        Ok(current.eq(expected))
    }

    /// Reject a result assembled after the source database or active WAL moved
    /// beyond the revision copied into this read-only Store.
    pub fn ensure_source_snapshot_current(&self) -> SqlResult<()> {
        if self.source_snapshot_unchanged()? {
            Ok(())
        } else {
            Err(sqlite_snapshot_changed())
        }
    }

    pub(crate) fn source_snapshot_database_len(&self) -> Option<u64> {
        self.source_snapshot_state
            .as_ref()
            .map(|state| state.database.len)
    }

    pub fn begin_read_snapshot(&self) -> SqlResult<()> {
        self.conn
            .execute_batch("BEGIN DEFERRED; SELECT 1 FROM meta LIMIT 1")
    }

    pub fn end_read_snapshot(&self) -> SqlResult<()> {
        self.conn.execute_batch("ROLLBACK")
    }

    /// All paths currently in the index. The indexer uses this to detect
    /// deletions — paths no longer on disk get purged at the end of an index run.
    /// Every C/C++ enum row with its name qualified by its parent rows.
    pub(crate) fn cpp_enum_rows(&self) -> SqlResult<Vec<CppEnumRow>> {
        let mut stmt = self.conn.prepare(
            "WITH RECURSIVE chain(enum_id, parent, key) AS (
                 SELECT id, parent_id, name FROM symbols
                  WHERE kind = 'enum' AND language = 'cpp'
                 UNION ALL
                 SELECT chain.enum_id, symbols.parent_id,
                        CASE WHEN symbols.name = '<module>' THEN chain.key
                             ELSE symbols.name || '::' || chain.key END
                   FROM chain JOIN symbols ON symbols.id = chain.parent
             )
             SELECT symbols.file_path, chain.key, symbols.signature
               FROM chain JOIN symbols ON symbols.id = chain.enum_id
              WHERE chain.parent IS NULL
              ORDER BY symbols.file_path, symbols.id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CppEnumRow {
                file_path: row.get(0)?,
                key: row.get(1)?,
                signature: row.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub fn indexed_paths(&self) -> SqlResult<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT path FROM files ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    pub(crate) fn rust_entrypoints(&self, limit: usize) -> SqlResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT path FROM files
             WHERE path IN ('src/lib.rs', 'src/main.rs')
                OR path GLOB '*/src/lib.rs' OR path GLOB '*/src/main.rs'
             ORDER BY path LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |row| row.get(0))?;
        rows.collect()
    }

    pub(crate) fn indexed_paths_bounded(&self, limit: usize) -> SqlResult<(Vec<String>, bool)> {
        let requested = limit.saturating_add(1).min(1_000_001);
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM files ORDER BY path LIMIT ?1")?;
        let rows = stmt.query_map(params![requested as i64], |row| row.get::<_, String>(0))?;
        let mut paths = rows.collect::<SqlResult<Vec<_>>>()?;
        let truncated = paths.len() > limit;
        paths.truncate(limit);
        Ok((paths, truncated))
    }

    /// Find symbols whose name matches exactly. Optional `kind` and `language` filters.
    pub fn search_symbols(
        &self,
        name: &str,
        kind: Option<&str>,
        language: Option<&str>,
    ) -> SqlResult<Vec<Symbol>> {
        let sql = format!(
            "SELECT {SYMBOL_COLS}
             FROM symbols
             WHERE name = ?1
               AND (?2 IS NULL OR kind = ?2)
               AND (?3 IS NULL OR language = ?3)
             ORDER BY file_path, line_start"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![name, kind, language], Self::row_to_symbol)?;
        rows.collect()
    }

    pub(crate) fn search_symbols_bounded(
        &self,
        name: &str,
        kind: Option<&str>,
        language: Option<&str>,
        file: Option<&str>,
        line: Option<u32>,
        limit: usize,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        let sql = format!(
            "WITH matching AS (
                 SELECT {SYMBOL_COLS}
                 FROM symbols
                 WHERE name = ?1
                   AND (?2 IS NULL OR kind = ?2)
                   AND (?3 IS NULL OR language = ?3)
                   AND (?4 IS NULL OR file_path = ?4)
                   AND (?5 IS NULL OR line_start = ?5)
             )
             SELECT {SYMBOL_COLS}, COUNT(*) OVER() AS total FROM matching
             ORDER BY file_path, line_start, line_end, name, kind, id
             LIMIT ?6"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                name,
                kind,
                language,
                file,
                line,
                i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
            ],
            |row| Ok((Self::row_to_symbol(row)?, row.get::<_, i64>(9)?)),
        )?;
        let mut total = 0;
        let mut symbols = Vec::with_capacity(limit);
        for row in rows {
            let (symbol, row_total) = row?;
            total = row_total;
            if symbols.len() < limit {
                symbols.push(symbol);
            }
        }
        Ok((total.clamp(0, i64::from(u32::MAX)) as u32, symbols))
    }

    /// Raw named-declaration candidates for spec resolution. Compound namespace
    /// names and nested namespace nodes must expose the same final component.
    pub(crate) fn spec_symbol_candidates(
        &self,
        name: &str,
        language: Option<&str>,
    ) -> SqlResult<Vec<Symbol>> {
        let sql = format!(
            "SELECT {SYMBOL_COLS} FROM symbols
             WHERE name = ?1 AND (?2 IS NULL OR language = ?2)
             UNION ALL
             SELECT {SYMBOL_COLS} FROM symbols
             WHERE kind = 'namespace' AND name != ?1
               AND (substr(name, -length(?1) - 1) = '.' || ?1
                    OR substr(name, -length(?1) - 2) = '::' || ?1)
               AND (?2 IS NULL OR language = ?2)
             ORDER BY file_path, line_start"
        );
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(params![name, language], Self::row_to_symbol)?;
        rows.collect()
    }

    /// Fully-qualified namespace ancestor chain for a symbol. Extractors record
    /// nested namespaces as ordinary parent symbols, so `AppA.Common` must not
    /// collapse with `AppB.Common` merely because the nearest node is named
    /// `Common` in both files.
    pub fn enclosing_namespace(&self, symbol_id: i64) -> SqlResult<Option<String>> {
        self.conn.query_row(
            "WITH RECURSIVE ancestors(id, name, kind, parent_id, depth) AS (
                     SELECT id, name, kind, parent_id, 0
                     FROM symbols
                     WHERE id = ?1
                   UNION ALL
                     SELECT parent.id, parent.name, parent.kind, parent.parent_id,
                            ancestors.depth + 1
                     FROM ancestors
                     JOIN symbols parent ON parent.id = ancestors.parent_id
                 )
                 SELECT group_concat(name, '.')
                 FROM (
                     SELECT name
                     FROM ancestors
                     WHERE kind = 'namespace'
                     ORDER BY depth DESC
                 )",
            params![symbol_id],
            |row| row.get(0),
        )
    }

    /// Callers of a symbol — name/type candidates compatible with the known
    /// call syntax. Receiver calls cannot bind to free Rust functions. The
    /// `to_type` match catches Rust constructor /
    /// associated-function calls like `SessionStore::new()` that would otherwise
    /// hide under the leaf name (`new`). Optional `language` filter (defends
    /// against cross-language name collisions in monorepos).
    ///
    /// `edge_kind`:
    ///   - `None` → `'calls'` (historical "who calls X")
    ///   - `Some("imports")` → who imports X (returns module pseudo-symbols)
    ///   - `Some("inherits")` → who inherits from X (when extractors emit inherit edges)
    ///   - `Some("references")` → who refers to X as a value or in macro tokens
    pub fn callers_of(
        &self,
        name: &str,
        language: Option<&str>,
        edge_kind: Option<&str>,
    ) -> SqlResult<Vec<Symbol>> {
        self.callers_of_rows(name, language, edge_kind, None)
            .map(|(_, callers)| callers)
    }

    pub(crate) fn callers_of_bounded(
        &self,
        name: &str,
        language: Option<&str>,
        edge_kind: Option<&str>,
        limit: usize,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        self.callers_of_rows(name, language, edge_kind, Some(limit))
    }

    fn callers_of_rows(
        &self,
        name: &str,
        language: Option<&str>,
        edge_kind: Option<&str>,
        limit: Option<usize>,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        let matching_sql = format!(
            "WITH targets AS MATERIALIZED (
                 SELECT DISTINCT kind FROM symbols WHERE name = ?1
             ), matching AS (
                 SELECT DISTINCT {SYMBOL_COLS_S}
                 FROM symbols s
                 JOIN edges e ON e.from_id = s.id
                 WHERE e.kind = COALESCE(?3, 'calls')
                   AND (e.to_name = ?1 OR e.to_type = ?1)
                   AND (
                       NOT EXISTS (SELECT 1 FROM targets)
                       OR EXISTS (
                           SELECT 1 FROM targets target
                           WHERE (e.to_name = ?1 AND ({EDGE_NAME_MATCH_SQL}))
                              OR (e.to_type = ?1 AND ({EDGE_TYPE_MATCH_SQL}))
                       )
                   )
                   AND (?2 IS NULL OR s.language = ?2)
             )"
        );
        match limit {
            None => {
                let sql = format!(
                    "{matching_sql}
                     SELECT {SYMBOL_COLS} FROM matching
                     ORDER BY file_path, line_start, name, kind, id"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows =
                    stmt.query_map(params![name, language, edge_kind], Self::row_to_symbol)?;
                let callers: Vec<_> = rows.collect::<SqlResult<_>>()?;
                let total = u32::try_from(callers.len()).unwrap_or(u32::MAX);
                Ok((total, callers))
            }
            Some(limit) => {
                let sql = format!(
                    "{matching_sql}
                     SELECT {SYMBOL_COLS}, COUNT(*) OVER() AS total FROM matching
                     ORDER BY file_path, line_start, name, kind, id
                     LIMIT ?4"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![
                        name,
                        language,
                        edge_kind,
                        i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
                    ],
                    |row| Ok((Self::row_to_symbol(row)?, row.get::<_, i64>(9)?)),
                )?;
                let mut total = 0;
                let mut callers = Vec::with_capacity(limit);
                for row in rows {
                    let (caller, row_total) = row?;
                    total = row_total;
                    if callers.len() < limit {
                        callers.push(caller);
                    }
                }
                Ok((total.clamp(0, i64::from(u32::MAX)) as u32, callers))
            }
        }
    }

    /// Callees of a symbol-id — names it references via the given edge kind.
    /// `edge_kind = None` defaults to `'calls'`.
    pub fn callees_of(
        &self,
        symbol_id: i64,
        edge_kind: Option<&str>,
    ) -> SqlResult<Vec<(String, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT to_name, line FROM edges
             WHERE from_id = ?1 AND kind = COALESCE(?2, 'calls')
             ORDER BY line",
        )?;
        let rows = stmt.query_map(params![symbol_id, edge_kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
        })?;
        rows.collect()
    }

    pub(crate) fn callees_of_bounded(
        &self,
        symbol_id: i64,
        edge_kind: Option<&str>,
        limit: usize,
    ) -> SqlResult<CountedCalleeRows> {
        let mut stmt = self.conn.prepare(
            "WITH matching AS (
                 SELECT DISTINCT to_name, line FROM edges
                 WHERE from_id = ?1 AND kind = COALESCE(?2, 'calls')
             )
             SELECT to_name, line, COUNT(*) OVER() AS total FROM matching
             ORDER BY line, to_name
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                symbol_id,
                edge_kind,
                i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok((
                    (row.get::<_, String>(0)?, row.get::<_, u32>(1)?),
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        let mut total = 0;
        let mut callees = Vec::with_capacity(limit);
        for row in rows {
            let (callee, row_total) = row?;
            total = row_total;
            if callees.len() < limit {
                callees.push(callee);
            }
        }
        Ok((total.clamp(0, i64::from(u32::MAX)) as u32, callees))
    }

    pub(crate) fn symbol_language(&self, id: i64) -> SqlResult<String> {
        self.conn
            .query_row("SELECT language FROM symbols WHERE id = ?1", [id], |row| {
                row.get(0)
            })
    }

    /// A unique compatible indexed candidate, not compiler or runtime binding.
    /// Explicit target scope cannot discard compatible definitions in other files.
    pub(crate) fn call_candidate_evidence(
        &self,
        from: &Symbol,
        selected: &Symbol,
        language: &str,
    ) -> SqlResult<CallCandidateEvidence> {
        const EDGE_LIMIT: usize = 128;
        struct Call {
            to_id: Option<i64>,
            name: String,
            line: u32,
            path: Option<String>,
            prefix: Option<String>,
            kind: Option<String>,
        }
        let mut edges = self.conn.prepare(
            "SELECT to_id, to_name, line, to_path, to_type, target_kind FROM edges
             WHERE from_id = ?1 AND kind = 'calls' AND (to_name = ?2 OR to_type = ?2)
             ORDER BY line, id LIMIT ?3",
        )?;
        let calls = edges
            .query_map(
                params![from.id, selected.name, (EDGE_LIMIT + 1) as i64],
                |row| {
                    Ok(Call {
                        to_id: row.get(0)?,
                        name: row.get(1)?,
                        line: row.get(2)?,
                        path: row.get(3)?,
                        prefix: row.get(4)?,
                        kind: row.get(5)?,
                    })
                },
            )?
            .collect::<SqlResult<Vec<_>>>()?;
        const TARGET_LIMIT: usize = 128;
        let mut candidates = self.conn.prepare(&format!(
            "WITH e(to_id, to_name, to_type, target_kind) AS (VALUES (?1, ?2, ?3, ?4))
             SELECT target.id, target.kind, target.file_path, target.parent_id
             FROM e JOIN symbols target ON target.name = ?5 AND target.language = ?6
             WHERE target.kind NOT IN ('module', 'impl')
               AND (e.to_id IS NULL OR target.id = e.to_id)
               AND ((?7 = 'name' AND e.to_name = target.name AND ({EDGE_NAME_MATCH_SQL}))
                    OR (?7 = 'type' AND e.to_type = target.name AND ({EDGE_TYPE_MATCH_SQL})))
             ORDER BY target.id LIMIT ?8"
        ))?;
        let mut parent_query = self
            .conn
            .prepare("SELECT name, file_path, parent_id FROM symbols WHERE id = ?1")?;
        let mut unresolved = None;
        for call in calls.iter().take(EDGE_LIMIT) {
            let basis = if call.name == selected.name {
                "name"
            } else {
                "type"
            };
            let scoped = basis == "name" && call.kind.as_deref() == Some("scoped");
            if scoped
                && matches!(
                    call.prefix.as_deref(),
                    None | Some("" | "crate" | "self" | "super" | "Self")
                )
            {
                unresolved = Some("call_target_scope_unresolved");
                continue;
            }
            let targets = candidates
                .query_map(
                    params![
                        call.to_id,
                        call.name,
                        call.prefix,
                        call.kind,
                        selected.name,
                        language,
                        basis,
                        (TARGET_LIMIT + 1) as i64
                    ],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                        ))
                    },
                )?
                .collect::<SqlResult<Vec<_>>>()?;
            if targets.len() > TARGET_LIMIT {
                unresolved = Some("call_target_limit");
                continue;
            }
            let mut ids = Vec::new();
            let mut malformed = false;
            for (id, kind, file, parent) in targets {
                // Validate ancestry before narrowing by a prefix. Corruption
                // must not hide a competing method and manufacture uniqueness.
                if language == "rust" && kind == "method" && parent.is_none() {
                    malformed = true;
                    break;
                }
                let mut current = parent;
                let mut seen = HashSet::from([id]);
                let mut immediate_name = None;
                while let Some(parent_id) = current {
                    if seen.len() >= 64 || !seen.insert(parent_id) {
                        malformed = true;
                        break;
                    }
                    let row = parent_query
                        .query_row([parent_id], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<i64>>(2)?,
                            ))
                        })
                        .optional()?;
                    let Some((name, parent_file, next)) = row else {
                        malformed = true;
                        break;
                    };
                    if parent_file != file {
                        malformed = true;
                        break;
                    }
                    if immediate_name.is_none() {
                        immediate_name = Some(name);
                    }
                    current = next;
                }
                if malformed {
                    break;
                }
                if !scoped || immediate_name.as_deref() == call.prefix.as_deref() {
                    ids.push(id);
                }
            }
            if malformed {
                unresolved = Some("call_target_parent_invalid");
            } else if ids.len() > 1 {
                unresolved = Some("call_target_ambiguous");
            } else if ids.first().is_some_and(|id| *id == selected.id) {
                return Ok(CallCandidateEvidence::Unique(CallWitness {
                    line: call.line,
                    to_path: call.path.clone(),
                    to_type: call.prefix.clone(),
                    target_kind: call.kind.clone(),
                    match_basis: basis,
                }));
            } else if scoped || !ids.is_empty() {
                unresolved = Some("call_target_scope_unresolved");
            }
        }
        if calls.len() > EDGE_LIMIT {
            unresolved = Some("call_candidate_limit");
        }
        Ok(match unresolved {
            Some(reason) => CallCandidateEvidence::Unresolved(reason),
            None => CallCandidateEvidence::Missing,
        })
    }

    /// The bounded walk behind `mmcg_impact` and `change_impact` follows calls
    /// and references up to `max_depth`. The first step matches seed names and types.
    /// Subsequent steps retain the matched symbol's identity. A callback or
    /// macro reference is potential impact, not a proven runtime invocation.
    /// Bounded on three axes:
    /// seed count (≤ 200), `max_depth` (1..=10 — mirrors the `mmcg_impact`
    /// tool's advertised cap), and `row_limit` (≤ 5001, the caller's row cap).
    /// Optional `language` restricts every step of the walk (not just the
    /// final rows) to that language, matching `mmcg_impact`'s documented
    /// filter — `change_impact` always passes `None`. Additionally wrapped in
    /// its own tight `with_work_budget` (2s / 250k ticks) so a dense
    /// name-collision graph can't run away even under a generous outer guard
    /// — nested budgets compose by min, so an outer guard installed by the
    /// MCP/CLI dispatch boundary only ever *tightens* this, never loosens it.
    pub fn impact_of_many_bounded(
        &self,
        names: &[String],
        max_depth: u32,
        row_limit: usize,
        language: Option<&str>,
    ) -> SqlResult<(u32, Vec<SeedImpact>)> {
        let seeds = names.iter().map(|name| ImpactTarget {
            name,
            definition: None,
        });
        let (total, rows) = self.impact_from_seeds(seeds, max_depth, row_limit, language, &[])?;
        Ok((
            total,
            rows.into_iter()
                .map(|hit| SeedImpact {
                    seed: names[hit.seed_indices[0]].clone(),
                    symbol: hit.symbol,
                    depth: hit.depth,
                })
                .collect(),
        ))
    }

    pub(crate) fn impact_from_seeds<'a>(
        &self,
        seeds: impl ExactSizeIterator<Item = ImpactTarget<'a>>,
        max_depth: u32,
        row_limit: usize,
        language: Option<&str>,
        crates: &[RustCrateBinding],
    ) -> SqlResult<(u32, Vec<ImpactHit>)> {
        if !(1..=200).contains(&seeds.len()) {
            return Err(rusqlite::Error::InvalidParameterName(
                "seed_count".to_string(),
            ));
        }
        if !(1..=10).contains(&max_depth) {
            return Err(rusqlite::Error::InvalidParameterName(
                "max_depth".to_string(),
            ));
        }
        if !(1..=5001).contains(&row_limit) {
            return Err(rusqlite::Error::InvalidParameterName(
                "row_limit".to_string(),
            ));
        }

        let mut groups = BTreeMap::new();
        for (index, seed) in seeds.enumerate() {
            groups.entry(seed).or_insert_with(Vec::new).push(index);
        }
        let mut values = Vec::with_capacity(4 * groups.len() + 3);
        let mut sources: Vec<Rc<[usize]>> = Vec::with_capacity(groups.len());
        let placeholders = groups
            .into_iter()
            .enumerate()
            .map(|(index, (seed, indices))| {
                sources.push(indices.into());
                values.push(SqlValue::Text(seed.name.into()));
                if let Some((file, line, kind)) = seed.definition {
                    values.push(SqlValue::Text(file.into()));
                    values.push(SqlValue::Integer(line.into()));
                    values.push(SqlValue::Text(kind.into()));
                    format!("({index}, ?, ?, ?, ?)")
                } else {
                    format!("({index}, ?, NULL, NULL, NULL)")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        let bindings = if crates.is_empty() {
            "(NULL, NULL, NULL)".to_owned()
        } else {
            for binding in crates {
                values.push(SqlValue::Text(binding.consumer.clone()));
                values.push(SqlValue::Text(binding.name.clone()));
                values.push(SqlValue::from(binding.root.clone()));
            }
            vec!["(?, ?, ?)"; crates.len()].join(",")
        };
        let depth_param = values.len() + 1;
        let limit_param = values.len() + 2;
        let lang_param = values.len() + 3;
        let name_match = format!(
            "({EDGE_NAME_MATCH_SQL}) AND ({RUST_IMPACT_VISIBLE_SQL})
             AND ({RUST_IMPACT_METHOD_SQL}) AND ({RUST_IMPACT_NAME_SQL})"
        );
        let type_match = format!(
            "({EDGE_TYPE_MATCH_SQL}) AND ({RUST_IMPACT_VISIBLE_SQL}) AND ({RUST_IMPACT_TYPE_SQL})"
        );
        // After the first hop, matching depends only on the target symbol. Share those
        // links across seeds, then recover each seed's minimum depths without listing paths.
        let sql = format!(
            "WITH RECURSIVE seed(idx, name, file, line, kind) AS (VALUES {placeholders}),
             rust_crates(consumer, name, root) AS (VALUES {bindings}),
             seed_targets AS MATERIALIZED (
                 SELECT seed.idx, target.id
                 FROM seed JOIN symbols target ON target.name = seed.name
                 WHERE (?{lang_param} IS NULL OR target.language = ?{lang_param})
                   AND (seed.file IS NULL OR (target.file_path = seed.file
                        AND target.line_start = seed.line AND target.kind = seed.kind))
             ),
             {RUST_IMPACT_BINDINGS_SQL},
             direct(seed, sym_id) AS MATERIALIZED (
                 SELECT seed.idx, s.id
                 FROM seed
                 JOIN edges e INDEXED BY idx_edges_impact_to_name
                   ON e.to_name = seed.name AND e.kind IN ('calls', 'references')
                 JOIN symbols s ON s.id = e.from_id
                 WHERE (?{lang_param} IS NULL OR s.language = ?{lang_param})
                   AND (
                       NOT EXISTS (SELECT 1 FROM seed_targets WHERE idx = seed.idx)
                       OR EXISTS (SELECT 1 FROM seed_targets st JOIN symbols target ON target.id = st.id
                                  WHERE st.idx = seed.idx AND ({name_match}))
                   )
               UNION
                 SELECT seed.idx, s.id
                 FROM seed
                 JOIN edges e INDEXED BY idx_edges_impact_to_type
                   ON e.to_type = seed.name
                  AND e.kind IN ('calls', 'references')
                  AND e.to_type IS NOT NULL
                  AND e.to_type <> ''
                 JOIN symbols s ON s.id = e.from_id
                 WHERE (?{lang_param} IS NULL OR s.language = ?{lang_param})
                   AND (
                       NOT EXISTS (SELECT 1 FROM seed_targets WHERE idx = seed.idx)
                       OR EXISTS (SELECT 1 FROM seed_targets st JOIN symbols target ON target.id = st.id
                                  WHERE st.idx = seed.idx AND ({type_match}))
                   )
             ),
             expanded(caller_of, sym_id, depth) AS MATERIALIZED (
                 SELECT NULL, sym_id, 1 FROM direct
               UNION
                 SELECT target.id, s.id, f.depth + 1
                 FROM expanded f JOIN symbols target ON target.id = f.sym_id
                 JOIN edges e INDEXED BY idx_edges_impact_to_name
                   ON e.to_name = target.name AND e.kind IN ('calls', 'references')
                 JOIN symbols s ON s.id = e.from_id
                 WHERE f.depth < ?{depth_param}
                   AND (f.depth = 1 OR NOT EXISTS (SELECT 1 FROM direct d WHERE d.sym_id = f.sym_id))
                   AND (?{lang_param} IS NULL OR s.language = ?{lang_param})
                   AND ({name_match})
               UNION
                 SELECT target.id, s.id, f.depth + 1
                 FROM expanded f JOIN symbols target ON target.id = f.sym_id
                 JOIN edges e INDEXED BY idx_edges_impact_to_type
                   ON e.to_type = target.name
                  AND e.kind IN ('calls', 'references')
                  AND e.to_type IS NOT NULL
                  AND e.to_type <> ''
                 JOIN symbols s ON s.id = e.from_id
                 WHERE f.depth < ?{depth_param}
                   AND (f.depth = 1 OR NOT EXISTS (SELECT 1 FROM direct d WHERE d.sym_id = f.sym_id))
                   AND (?{lang_param} IS NULL OR s.language = ?{lang_param})
                   AND ({type_match})
             ),
             links AS MATERIALIZED (
                 SELECT DISTINCT caller_of, sym_id FROM expanded WHERE caller_of IS NOT NULL
             ),
             walk(seed, sym_id, depth) AS (
                 SELECT seed, sym_id, 1 FROM direct
               UNION
                 SELECT walk.seed, links.sym_id, walk.depth + 1
                 FROM walk JOIN links ON links.caller_of = walk.sym_id
                 WHERE walk.depth < ?{depth_param}
             ),
             minimum AS (
                 SELECT seed, sym_id, MIN(depth) AS depth
                 FROM walk
                 GROUP BY seed, sym_id
             )
             SELECT {SYMBOL_COLS_S}, minimum.seed, minimum.depth,
                    COUNT(*) OVER() AS total
             FROM minimum
             JOIN symbols s ON s.id = minimum.sym_id
             ORDER BY minimum.depth, s.file_path, s.line_start, minimum.seed,
                      s.name, s.kind, s.id
             LIMIT ?{limit_param}"
        );
        values.push(SqlValue::Integer(max_depth as i64));
        values.push(SqlValue::Integer(row_limit as i64));
        values.push(match language {
            Some(lang) => SqlValue::Text(lang.to_string()),
            None => SqlValue::Null,
        });

        let budget = impact_precision_budget();
        self.with_local_work_budget(budget, || {
            let mut statement = self.conn.prepare(&sql)?;
            let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
                Ok((
                    ImpactHit {
                        seed_indices: sources[usize::from(row.get::<_, u16>(9)?)].clone(),
                        symbol: Self::row_to_symbol(row)?,
                        depth: row.get(10)?,
                    },
                    row.get::<_, i64>(11)?,
                ))
            })?;
            let mut total = 0_i64;
            let mut impact = Vec::with_capacity(row_limit);
            for row in rows {
                let (entry, row_total) = row?;
                total = row_total;
                impact.push(entry);
            }
            Ok((total.clamp(0, i64::from(u32::MAX)) as u32, impact))
        })
    }

    pub(crate) fn rust_imported_method_calls(
        &self,
        main: &str,
        library: &str,
        limit: usize,
    ) -> SqlResult<Vec<(String, Symbol)>> {
        let sql = format!(
            "WITH RECURSIVE {RUST_IMPACT_BINDINGS_SQL},
             imports AS MATERIALIZED (
                 SELECT i.name, min(i.path) AS path
                 FROM symbols file JOIN rust_imports i ON i.scope_id = file.id
                 WHERE file.file_path = ?1 AND file.kind = 'module'
                   AND NOT EXISTS (SELECT 1 FROM symbols local WHERE local.parent_id = file.id
                                   AND local.kind = 'mod' AND local.name = ?2)
                 GROUP BY i.name HAVING count(DISTINCT i.path) = 1
             )
             SELECT {SYMBOL_COLS_S}, e.to_path
             FROM imports i
             CROSS JOIN rust_inherent owner ON i.path = ?2 || substr(owner.path, 6)
             CROSS JOIN symbols s INDEXED BY idx_symbols_parent ON s.parent_id = owner.id
             CROSS JOIN edges e INDEXED BY idx_edges_calls_to_name ON e.to_name = s.name
             CROSS JOIN symbols caller ON caller.id = e.from_id
             WHERE owner.root || 'main.rs' = ?1 AND s.file_path != ?1 AND s.kind = 'method'
               AND caller.file_path = ?1 AND e.kind = 'calls' AND e.target_kind = 'scoped'
               AND e.to_path = i.name || '::' || s.name
               AND EXISTS (SELECT 1 FROM symbols ty INDEXED BY idx_symbols_name
                           WHERE ty.name = owner.name AND ty.parent_id = owner.parent_id
                             AND ty.kind IN ('struct', 'enum'))
             GROUP BY e.to_path HAVING count(DISTINCT s.id) = 1
             LIMIT ?3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![main, library, limit as i64], |row| {
            Ok((row.get(9)?, Self::row_to_symbol(row)?))
        })?;
        rows.collect()
    }

    pub fn scoped_paths_in_components(
        &self,
        components: &[String],
        row_limit: usize,
    ) -> SqlResult<Vec<String>> {
        if components.is_empty() || row_limit == 0 || row_limit > 50_001 {
            return Ok(Vec::new());
        }
        let placeholders = (1..=components.len())
            .map(|index| format!("(?{index})"))
            .collect::<Vec<_>>()
            .join(",");
        let limit_param = components.len() + 1;
        let sql = format!(
            "WITH component(path) AS (VALUES {placeholders})
             SELECT f.path
             FROM files f
             WHERE EXISTS (
                 SELECT 1 FROM component c
                 WHERE (c.path = '.' AND instr(f.path, '/') = 0)
                    OR (c.path != '.' AND (
                        f.path = c.path OR
                        substr(f.path, 1, length(c.path) + 1) = c.path || '/'
                    ))
             )
             ORDER BY f.path
             LIMIT ?{limit_param}"
        );
        let mut values: Vec<SqlValue> = components.iter().cloned().map(SqlValue::Text).collect();
        values.push(SqlValue::Integer(row_limit as i64));
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), |row| row.get(0))?;
        rows.collect()
    }

    pub fn test_symbols_in_components(
        &self,
        components: &[String],
        row_limit: usize,
    ) -> SqlResult<Vec<Symbol>> {
        if components.is_empty() || row_limit == 0 || row_limit > 501 {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        self.visit_component_tests(components, row_limit, SYMBOL_COLS_S, |symbol| {
            rows.push(symbol);
            true
        })?;
        Ok(rows)
    }

    pub(crate) fn scan_component_tests(
        &self,
        components: &[String],
        mut visit: impl FnMut(Symbol) -> bool,
    ) -> SqlResult<bool> {
        if components.is_empty() {
            return Ok(true);
        }
        let mut count = 0;
        self.visit_component_tests(
            components,
            HEURISTIC_SYMBOL_LIMIT + 1,
            "s.id, s.name, s.kind, s.file_path, s.line_start, s.line_end, NULL, s.parent_id, s.decorators",
            |symbol| {
                count += 1;
                count <= HEURISTIC_SYMBOL_LIMIT && visit(symbol)
            },
        )
    }

    fn visit_component_tests(
        &self,
        components: &[String],
        row_limit: usize,
        columns: &str,
        mut visit: impl FnMut(Symbol) -> bool,
    ) -> SqlResult<bool> {
        let placeholders = (1..=components.len())
            .map(|index| format!("(?{index})"))
            .collect::<Vec<_>>()
            .join(",");
        let limit_param = components.len() + 1;
        let sql = format!(
            "WITH component(path) AS (VALUES {placeholders})
             SELECT {columns}
             FROM symbols s
             WHERE s.kind != 'module'
               AND EXISTS (
                   SELECT 1 FROM component c
                   WHERE (c.path = '.' AND instr(s.file_path, '/') = 0)
                      OR (c.path != '.' AND (
                          s.file_path = c.path OR
                          substr(s.file_path, 1, length(c.path) + 1) = c.path || '/'
                      ))
               )
               AND (
                   ((
                       lower(s.file_path) LIKE 'test_%'
                       OR lower(s.file_path) LIKE '%/test_%'
                       OR lower(s.file_path) LIKE '%/tests/%'
                       OR lower(s.file_path) LIKE '%/test/%'
                       OR lower(s.file_path) LIKE '%/spec/%'
                       OR lower(s.file_path) LIKE '%.test.%'
                       OR lower(s.file_path) LIKE '%.spec.%'
                       OR lower(s.file_path) LIKE '%_test.rs'
                       OR lower(s.file_path) LIKE '%tests.rs'
                   ) AND (
                       lower(s.name) LIKE 'test%'
                       OR lower(s.name) IN ('it', 'spec')
                   ))
                   OR instr(COALESCE(s.decorators, ''), ',test,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',tokio::test,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',async_std::test,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',Fact,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',Theory,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',TestMethod,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',TestCase,') > 0
                   OR instr(COALESCE(s.decorators, ''), ',ParameterizedTest,') > 0
               )
               AND lower(s.name) NOT IN (
                   'setup', 'teardown', 'setup_method', 'teardown_method',
                   'beforeeach', 'aftereach', 'beforeall', 'afterall',
                   'testinitialize', 'testcleanup'
               )
               AND instr(COALESCE(s.decorators, ''), ',fixture,') = 0
               AND instr(COALESCE(s.decorators, ''), ',pytest.fixture,') = 0
               AND instr(COALESCE(s.decorators, ''), ',SetUp,') = 0
               AND instr(COALESCE(s.decorators, ''), ',TearDown,') = 0
             ORDER BY s.file_path, s.line_start, s.name, s.kind, s.id
             LIMIT ?{limit_param}"
        );
        let mut values: Vec<SqlValue> = components.iter().cloned().map(SqlValue::Text).collect();
        values.push(SqlValue::Integer(row_limit as i64));
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), Self::row_to_symbol)?;
        for row in rows {
            if !visit(row?) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Incoming-edge count per file: for every defining file, how many
    /// call/import/inherit edges resolve (by leaf name or type prefix) to a
    /// symbol declared there. This is the file-level centrality signal — the
    /// most depended-on files. Name-based like `callers`/`impact`, so it pools
    /// across same-named symbols in different files; a ranking heuristic, not an
    /// exact reference count. Bounded by `limit`; `module` synthetics excluded.
    pub fn file_in_degrees_scoped(
        &self,
        scope: &str,
        kind: &str,
        production_only: bool,
        limit: usize,
    ) -> SqlResult<Vec<FileInDegree>> {
        let references = reference_groups_ctes();
        let sql = format!(
            "WITH {references}, refs AS (
                 SELECT nm, target_kind, COUNT(*) AS edge_count
                 FROM target_refs
                 GROUP BY nm, target_kind
             )
             SELECT s.file_path AS file, SUM(r.edge_count) AS deg
             FROM refs r
             JOIN symbols s ON s.name = r.nm AND s.kind = r.target_kind
             WHERE s.kind != 'module'
               AND (
                   ?2 = 'root'
                   OR (?2 = 'file' AND s.file_path = ?1)
                   OR (
                       ?2 = 'directory'
                       AND substr(s.file_path, 1, length(?1) + 1) = ?1 || '/'
                   )
               )
               AND (?3 = 0 OR s.production = 1)
             GROUP BY s.file_path
             ORDER BY deg DESC, s.file_path
             LIMIT ?4"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![scope, kind, production_only, limit as i64], |r| {
            Ok(FileInDegree {
                file: r.get(0)?,
                in_degree: r.get::<_, i64>(1)? as u32,
            })
        })?;
        rows.collect()
    }

    /// Largest files by their last symbol's end line. Exact line count is not
    /// stored, so this is a maintainability ranking proxy. Honors
    /// `production_only`; bounded by `limit`.
    pub(crate) fn largest_files_scoped(
        &self,
        scope: &str,
        kind: &str,
        production_only: bool,
        limit: usize,
    ) -> SqlResult<Vec<FileSize>> {
        let sql = "SELECT file_path AS file, MAX(line_end) AS lines
             FROM symbols
             WHERE line_end > 0
               AND (
                   ?2 = 'root'
                   OR (?2 = 'file' AND file_path = ?1)
                   OR (
                       ?2 = 'directory'
                       AND substr(file_path, 1, length(?1) + 1) = ?1 || '/'
                   )
               )
               AND (?3 = 0 OR production = 1)
             GROUP BY file_path
             ORDER BY lines DESC, file_path
             LIMIT ?4";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![scope, kind, production_only, limit as i64], |r| {
            Ok(FileSize {
                file: r.get(0)?,
                lines: r.get::<_, i64>(1)? as u32,
            })
        })?;
        rows.collect()
    }

    /// Symbols with no compatible call, value, macro, import or inheritance reference.
    /// These are candidates, not proof of dead code. Excludes synthetic
    /// `<module>` rows (never "called") and symbols with framework-registered
    /// decorators (pytest, FastAPI/Flask routes, Triton/Numba JIT, Click
    /// commands, Celery tasks, Rust `#[test]` / `#[tokio::main]`), conventional
    /// `main` entry points, and pytest-convention test functions (`test_*` in
    /// test files).
    ///
    /// **Remaining false-positives** (caller responsibility):
    /// - Framework handlers without decorators and other custom entry points
    /// - Dynamic dispatch / reflection / trait objects whose calls don't surface
    /// - Cross-language calls
    /// - Functions registered via dict / list at runtime
    ///
    /// Optional `kind` (e.g. "function") and `language` filters.
    pub fn unreferenced(
        &self,
        kind: Option<&str>,
        language: Option<&str>,
    ) -> SqlResult<Vec<Symbol>> {
        let candidates = unreferenced_candidates_sql();
        let sql = format!(
            "{candidates} SELECT {SYMBOL_COLS} FROM candidates
             ORDER BY file_path, line_start, name, kind, id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![kind, language, "", "root", false],
            Self::row_to_symbol,
        )?;
        rows.collect()
    }

    pub(crate) fn unreferenced_bounded(
        &self,
        kind: Option<&str>,
        language: Option<&str>,
        scope: &str,
        scope_kind: &str,
        production_only: bool,
        limit: usize,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        let candidates = unreferenced_candidates_sql();
        let rows_sql = format!(
            "{candidates} SELECT {SYMBOL_COLS}, COUNT(*) OVER() AS total FROM candidates
             ORDER BY file_path, line_start, name, kind, id
             LIMIT ?6"
        );
        let mut stmt = self.conn.prepare(&rows_sql)?;
        let rows = stmt.query_map(
            params![
                kind,
                language,
                scope,
                scope_kind,
                production_only,
                i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
            ],
            |row| Ok((Self::row_to_symbol(row)?, row.get::<_, i64>(9)?)),
        )?;
        let mut count = 0;
        let mut symbols = Vec::with_capacity(limit);
        for row in rows {
            let (symbol, total) = row?;
            count = total;
            if symbols.len() < limit {
                symbols.push(symbol);
            }
        }
        Ok((count.clamp(0, i64::from(u32::MAX)) as u32, symbols))
    }

    /// Symbols defined under `path_prefix` referenced from at least one file
    /// OUTSIDE the prefix. "Empirical API surface" — independent of declared
    /// visibility (which mmcg doesn't extract).
    ///
    /// `path_prefix` is a literal string prefix. SQL wildcard characters have
    /// no special meaning. Optional `language` filter.
    pub fn api_surface(&self, path_prefix: &str, language: Option<&str>) -> SqlResult<Vec<Symbol>> {
        self.api_surface_rows(path_prefix, language, None)
            .map(|(_, symbols)| symbols)
    }

    pub(crate) fn api_surface_bounded(
        &self,
        path_prefix: &str,
        language: Option<&str>,
        limit: usize,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        self.api_surface_rows(path_prefix, language, Some(limit))
    }

    fn api_surface_rows(
        &self,
        path_prefix: &str,
        language: Option<&str>,
        limit: Option<usize>,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        let references = reference_groups_ctes();
        let surface_sql = format!(
            "WITH {references}, external_refs AS (
                 SELECT DISTINCT r.nm, r.target_kind
                 FROM target_refs r
                 JOIN symbols caller ON caller.id = r.from_id
                 WHERE substr(caller.file_path, 1, length(?1)) != ?1
             ), surface AS (
                 SELECT DISTINCT {SYMBOL_COLS_S}
                 FROM symbols s
                 JOIN external_refs r ON r.nm = s.name AND r.target_kind = s.kind
                 WHERE substr(s.file_path, 1, length(?1)) = ?1
                   AND (?2 IS NULL OR s.language = ?2)
                   AND s.kind != 'module'
             )"
        );
        match limit {
            None => {
                let sql = format!(
                    "{surface_sql}
                     SELECT {SYMBOL_COLS} FROM surface
                     ORDER BY file_path, line_start, name, kind, id"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![path_prefix, language], Self::row_to_symbol)?;
                let symbols: Vec<_> = rows.collect::<SqlResult<_>>()?;
                let total = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
                Ok((total, symbols))
            }
            Some(limit) => {
                let sql = format!(
                    "{surface_sql}
                     SELECT {SYMBOL_COLS}, COUNT(*) OVER() AS total FROM surface
                     ORDER BY file_path, line_start, name, kind, id
                     LIMIT ?3"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![
                        path_prefix,
                        language,
                        i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
                    ],
                    |row| Ok((Self::row_to_symbol(row)?, row.get::<_, i64>(9)?)),
                )?;
                let mut total = 0;
                let mut symbols = Vec::with_capacity(limit);
                for row in rows {
                    let (symbol, row_total) = row?;
                    total = row_total;
                    if symbols.len() < limit {
                        symbols.push(symbol);
                    }
                }
                Ok((total.clamp(0, i64::from(u32::MAX)) as u32, symbols))
            }
        }
    }

    /// Count each caller once, even if it calls a symbol on several lines.
    /// Pass a positive `top`. Each row carries the total before pagination,
    /// so `LIMIT 0` would discard the count along with the results.
    pub(crate) fn centrality_bounded(
        &self,
        path_prefix: Option<&str>,
        language: Option<&str>,
        kind: Option<&str>,
        top: u32,
    ) -> SqlResult<CountedCentralityRows> {
        let references = reference_groups_ctes();
        let sql = format!(
            "WITH {references}, deg AS (
                 SELECT nm, target_kind, COUNT(DISTINCT from_id) AS d
                 FROM target_refs WHERE kind = 'calls'
                 GROUP BY nm, target_kind
             ),
             defs AS (
                 SELECT name, COUNT(*) AS n FROM symbols WHERE kind != 'module' GROUP BY name
             )
             SELECT {SYMBOL_COLS_S}, deg.d AS in_degree, defs.n AS name_collision,
                    COUNT(*) OVER() AS total
             FROM symbols s
             JOIN deg ON deg.nm = s.name AND deg.target_kind = s.kind
             JOIN defs ON defs.name = s.name
             WHERE s.kind != 'module'
               AND (?1 IS NULL OR substr(s.file_path, 1, length(?1)) = ?1)
               AND (?2 IS NULL OR s.language = ?2)
               AND (?3 IS NULL OR s.kind = ?3)
             ORDER BY in_degree DESC, s.file_path, s.line_start
             LIMIT ?4"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![path_prefix, language, kind, top], |r| {
            let sym = Self::row_to_symbol(r)?;
            // in_degree / name_collision follow the 9 SYMBOL_COLS_S columns.
            let in_degree: u32 = r.get(9)?;
            let name_collision: u32 = r.get(10)?;
            let total: i64 = r.get(11)?;
            Ok((sym, in_degree, name_collision, total))
        })?;
        let mut total = 0;
        let mut results = Vec::new();
        for row in rows {
            let (symbol, in_degree, name_collision, row_total) = row?;
            total = row_total;
            results.push((symbol, in_degree, name_collision));
        }
        Ok((total.clamp(0, i64::from(u32::MAX)) as u32, results))
    }

    #[cfg(test)]
    fn map_paths(&self, scope: &str, kind: &str, limit: usize) -> SqlResult<Vec<String>> {
        self.map_paths_filtered(scope, kind, limit, false)
    }

    pub fn map_paths_filtered(
        &self,
        scope: &str,
        kind: &str,
        limit: usize,
        production_only: bool,
    ) -> SqlResult<Vec<String>> {
        let sql = "SELECT path
             FROM files
             WHERE (
                ?2 = 'root'
                OR (?2 = 'file' AND path = ?1)
                OR (
                    ?2 = 'directory'
                    AND substr(path, 1, length(?1) + 1) = ?1 || '/'
                )
             )
             AND (?4 = 0 OR production = 1)
             ORDER BY path
             LIMIT ?3";
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![scope, kind, limit as i64, production_only], |row| {
            row.get(0)
        })?;
        rows.collect()
    }

    pub fn map_boundaries_filtered(
        &self,
        components: &[MapBoundaryScope],
        limit_per_component: usize,
        global_limit: usize,
        production_only: bool,
    ) -> SqlResult<Vec<MapBoundaryRow>> {
        if components.is_empty() || limit_per_component == 0 || global_limit == 0 {
            return Ok(Vec::new());
        }
        let symbol_filter = maybe_production_symbol_filter(production_only, "s");
        let caller_filter = maybe_production_symbol_filter(production_only, "caller");
        // Prefix range predicates keep recursive scopes on idx_symbols_file.
        // Repository paths are normalized, and every string beginning with
        // `path || '/'` sorts before the exclusive `path || '0'` bound.
        let in_component = |column: &str| {
            format!(
                "(
                    (?2 = 1 AND (
                        (?1 = '' AND instr({column}, '/') = 0)
                        OR (
                            ?1 != ''
                            AND {column} >= ?1 || '/'
                            AND {column} < ?1 || '0'
                            AND instr(substr({column}, length(?1) + 2), '/') = 0
                        )
                    ))
                    OR (
                        ?2 = 0
                        AND {column} >= ?1 || '/'
                        AND {column} < ?1 || '0'
                    )
                )"
            )
        };
        let symbol_scope = in_component("s.file_path");
        let caller_scope = in_component("caller.file_path");
        let sql = format!(
            "WITH scoped_targets AS MATERIALIZED (
                 SELECT DISTINCT s.name, s.kind
                 FROM symbols s INDEXED BY idx_symbols_file
                 WHERE {symbol_scope}
                   AND s.kind != 'module'
                   {symbol_filter}
             ),
             boundary_targets AS MATERIALIZED (
                 SELECT target.name, target.kind
                 FROM scoped_targets target
                 CROSS JOIN edges e INDEXED BY idx_edges_calls_to_name
                 JOIN symbols caller ON caller.id = e.from_id
                 WHERE e.to_name = target.name AND e.kind = 'calls'
                   AND ({EDGE_NAME_MATCH_SQL})
                   AND NOT {caller_scope}
                   {caller_filter}
                 UNION
                 SELECT target.name, target.kind
                 FROM scoped_targets target
                 CROSS JOIN edges e INDEXED BY idx_edges_calls_to_type
                 JOIN symbols caller ON caller.id = e.from_id
                 WHERE e.to_type = target.name AND e.kind = 'calls'
                   AND e.to_type IS NOT NULL AND e.to_type <> ''
                   AND ({EDGE_TYPE_MATCH_SQL})
                   AND NOT {caller_scope}
                   {caller_filter}
             )
             SELECT {SYMBOL_COLS_S},
                    COALESCE(parent.file_path, '') AS parent_file_path,
                    COALESCE(parent.line_start, -1) AS parent_line_start,
                    COALESCE(parent.name, '') AS parent_name,
                    COALESCE(parent.kind, '') AS parent_kind,
                    COALESCE(parent.line_end, -1) AS parent_line_end,
                    COALESCE(parent.signature, '') AS parent_signature,
                    COALESCE(parent.decorators, '') AS parent_decorators
             FROM symbols s INDEXED BY idx_symbols_file
             LEFT JOIN symbols parent ON parent.id = s.parent_id
             JOIN boundary_targets target ON target.name = s.name
                  AND target.kind = s.kind
             WHERE {symbol_scope}
               AND s.kind != 'module'
               {symbol_filter}
             ORDER BY s.file_path, s.line_start, s.name, s.kind, s.line_end,
                      COALESCE(s.signature, ''), COALESCE(s.decorators, ''),
                      parent_file_path, parent_line_start, parent_name, parent_kind,
                      parent_line_end, parent_signature, parent_decorators
             LIMIT ?3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut ordered = components.iter().collect::<Vec<_>>();
        ordered.sort_by(|left, right| left.label.cmp(&right.label));
        let mut result = Vec::new();
        for component in ordered {
            let remaining = global_limit.saturating_sub(result.len());
            if remaining == 0 {
                break;
            }
            let direct_only = match component.match_mode {
                MapBoundaryMatch::Direct => 1,
                MapBoundaryMatch::Recursive => 0,
            };
            let row_limit = limit_per_component.min(remaining) as i64;
            let rows = stmt.query_map(params![component.path, direct_only, row_limit], |row| {
                Ok(MapBoundaryRow {
                    component: component.label.clone(),
                    symbol: Self::row_to_symbol(row)?,
                })
            })?;
            result.extend(rows.collect::<SqlResult<Vec<_>>>()?);
        }
        Ok(result)
    }

    pub fn map_centrality_filtered(
        &self,
        scope: &str,
        kind: &str,
        top_probe: usize,
        production_only: bool,
    ) -> SqlResult<Vec<MapCentralityRow>> {
        let definition_filter = maybe_production_symbol_filter(production_only, "s");
        let caller_filter = maybe_production_symbol_filter(production_only, "caller");
        let sql = format!(
            "WITH scoped_defs AS MATERIALIZED (
                 SELECT {SYMBOL_COLS_S},
                        COALESCE(parent.file_path, '') AS parent_file_path,
                        COALESCE(parent.line_start, -1) AS parent_line_start,
                        COALESCE(parent.name, '') AS parent_name,
                        COALESCE(parent.kind, '') AS parent_kind,
                        COALESCE(parent.line_end, -1) AS parent_line_end,
                        COALESCE(parent.signature, '') AS parent_signature,
                        COALESCE(parent.decorators, '') AS parent_decorators
                 FROM symbols s
                 LEFT JOIN symbols parent ON parent.id = s.parent_id
                 WHERE s.kind != 'module'
                   {definition_filter}
                   AND (
                       ?2 = 'root'
                       OR (?2 = 'file' AND s.file_path = ?1)
                       OR (?2 = 'directory' AND s.file_path >= ?1 || '/'
                           AND s.file_path < ?1 || '0')
                   )
             ),
             target_groups AS MATERIALIZED (
                 SELECT DISTINCT name, kind FROM scoped_defs
             ),
             degrees AS MATERIALIZED (
                 SELECT name, kind, COUNT(DISTINCT from_id) AS in_degree
                 FROM (
                     SELECT target.name, target.kind, e.from_id
                     FROM target_groups target
                     CROSS JOIN edges e INDEXED BY idx_edges_calls_to_name
                     JOIN symbols caller ON caller.id = e.from_id
                     WHERE e.to_name = target.name AND e.kind = 'calls'
                       AND ({EDGE_NAME_MATCH_SQL})
                       {caller_filter}
                     UNION ALL
                     SELECT target.name, target.kind, e.from_id
                     FROM target_groups target
                     CROSS JOIN edges e INDEXED BY idx_edges_calls_to_type
                     JOIN symbols caller ON caller.id = e.from_id
                     WHERE e.to_type = target.name AND e.kind = 'calls'
                       AND e.to_type IS NOT NULL AND e.to_type <> ''
                       AND ({EDGE_TYPE_MATCH_SQL})
                       {caller_filter}
                 ) GROUP BY name, kind
             ),
             collisions AS (
                 SELECT DISTINCT d.name,
                        (SELECT COUNT(*) FROM symbols s INDEXED BY idx_symbols_name
                         WHERE s.kind != 'module' AND s.name = d.name
                         {definition_filter}) AS name_collision
                 FROM scoped_defs d
             )
             SELECT d.id, d.name, d.kind, d.file_path, d.line_start, d.line_end,
                    d.signature, d.parent_id, d.decorators,
                    degrees.in_degree, collisions.name_collision
             FROM scoped_defs d
             JOIN degrees ON degrees.name = d.name AND degrees.kind = d.kind
             JOIN collisions ON collisions.name = d.name
             WHERE degrees.in_degree > 0
             ORDER BY (collisions.name_collision > 1), degrees.in_degree DESC,
                      d.file_path, d.line_start, d.name,
                      d.kind, d.line_end, COALESCE(d.signature, ''),
                      COALESCE(d.decorators, ''), d.parent_file_path,
                      d.parent_line_start, d.parent_name, d.parent_kind,
                      d.parent_line_end, d.parent_signature, d.parent_decorators
             LIMIT ?3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![scope, kind, top_probe as i64], |row| {
            Ok(MapCentralityRow {
                symbol: Self::row_to_symbol(row)?,
                in_degree: row.get(9)?,
                name_collision: row.get(10)?,
            })
        })?;
        rows.collect()
    }

    #[cfg(test)]
    fn map_import_edges(
        &self,
        scope: &str,
        kind: &str,
        limit: usize,
    ) -> SqlResult<Vec<(String, String)>> {
        self.map_import_edges_filtered(scope, kind, limit, false)
    }

    #[cfg(test)]
    fn map_import_edges_filtered(
        &self,
        scope: &str,
        kind: &str,
        limit: usize,
        production_only: bool,
    ) -> SqlResult<Vec<(String, String)>> {
        let rows =
            self.generic_map_import_edges_filtered(scope, kind, limit, production_only, true)?;
        let mut pairs: std::collections::BTreeSet<(String, String)> = rows.into_iter().collect();
        let (cpp_pairs, _) = self.cpp_include_pairs(Some((scope, kind)), limit, production_only)?;
        pairs.extend(cpp_pairs);
        Ok(pairs.into_iter().take(limit).collect())
    }

    /// Fetch the scoped import graph up to an exact work cap. Once more than
    /// `cap` distinct generic edges exist, callers only need the truncation
    /// fact: running an SCC algorithm on a partial graph would be misleading.
    /// Omitting ORDER BY lets SQLite stop as soon as that fact is known instead
    /// of sorting the entire monorepo graph.
    pub fn map_import_edges_capped_filtered(
        &self,
        scope: &str,
        kind: &str,
        cap: usize,
        production_only: bool,
    ) -> SqlResult<(Vec<(String, String)>, bool)> {
        let generic = self.generic_map_import_edges_filtered(
            scope,
            kind,
            cap.saturating_add(1),
            production_only,
            false,
        )?;
        if generic.len() > cap {
            return Ok((Vec::new(), true));
        }

        let (cpp_pairs, cpp_truncated) =
            self.cpp_include_pairs(Some((scope, kind)), cap, production_only)?;
        let mut pairs: std::collections::BTreeSet<(String, String)> = generic.into_iter().collect();
        pairs.extend(cpp_pairs);
        if cpp_truncated || pairs.len() > cap {
            return Ok((Vec::new(), true));
        }
        Ok((pairs.into_iter().collect(), false))
    }

    fn generic_map_import_edges_filtered(
        &self,
        scope: &str,
        kind: &str,
        limit: usize,
        production_only: bool,
        deterministic_top: bool,
    ) -> SqlResult<Vec<(String, String)>> {
        let source_filter = maybe_production_symbol_filter(production_only, "source");
        let target_filter = maybe_production_symbol_filter(production_only, "target");
        let order_clause =
            deterministic_top.then_some("ORDER BY source.file_path, target.file_path");
        let order_clause = order_clause.unwrap_or("");
        let sql = format!(
            "WITH target_files AS (
                 -- Pre-dedup (name, file_path) before joining import edges:
                 -- output is DISTINCT file pairs, so collapsing same-named
                 -- symbols within a file is identical to the previous
                 -- per-edge fanout join, one pass over `symbols` instead of
                 -- joining every edge to every same-named symbol.
                 SELECT DISTINCT target.name, target.file_path
                 FROM symbols target
                 WHERE 1 = 1
                 {target_filter}
             )
             SELECT DISTINCT source.file_path, target.file_path
             FROM edges e
             JOIN symbols source ON source.id = e.from_id
             JOIN target_files target ON target.name = e.to_name
             WHERE e.kind = 'imports'
               AND (source.language IS NULL OR source.language != 'cpp')
               AND source.file_path != target.file_path
               {source_filter}
               AND (
                   ?2 = 'root'
                   OR (?2 = 'file' AND source.file_path = ?1)
                   OR (
                       ?2 = 'directory'
                       AND substr(source.file_path, 1, length(?1) + 1) = ?1 || '/'
                   )
               )
               AND (
                   ?2 = 'root'
                   OR (?2 = 'file' AND target.file_path = ?1)
                   OR (
                       ?2 = 'directory'
                       AND substr(target.file_path, 1, length(?1) + 1) = ?1 || '/'
                   )
               )
             {order_clause}
             LIMIT ?3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![scope, kind, limit as i64], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect()
    }

    /// Resolve syntactic C/C++ `#include` edges to indexed files. Includes are
    /// file dependencies, unlike `using` declarations, and therefore cannot
    /// be resolved through a target symbol's leaf name.
    fn cpp_include_pairs(
        &self,
        scope: Option<(&str, &str)>,
        pair_limit: usize,
        production_only: bool,
    ) -> SqlResult<(std::collections::BTreeSet<(String, String)>, bool)> {
        let source_filter = maybe_production_symbol_filter(production_only, "source");
        let target_filter = maybe_production_symbol_filter(production_only, "target");
        let scope_path = scope.map(|(path, _)| path);
        let scope_kind = scope.map(|(_, kind)| kind);

        let target_sql = format!(
            "SELECT DISTINCT target.file_path
             FROM symbols target
             WHERE target.language = 'cpp'
               {target_filter}
               AND (
                   ?2 IS NULL OR ?2 = 'root'
                   OR (?2 = 'file' AND target.file_path = ?1)
                   OR (
                       ?2 = 'directory'
                       AND substr(target.file_path, 1, length(?1) + 1) = ?1 || '/'
                   )
               )
             ORDER BY target.file_path"
        );
        let mut target_stmt = self.conn.prepare(&target_sql)?;
        let target_paths: Vec<String> = target_stmt
            .query_map(params![scope_path, scope_kind], |row| row.get(0))?
            .collect::<SqlResult<_>>()?;
        let target_set: std::collections::BTreeSet<String> = target_paths.iter().cloned().collect();

        let mut by_suffix: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for path in &target_paths {
            let lower = path.to_ascii_lowercase();
            let basename = lower.rsplit('/').next().unwrap_or(&lower).to_string();
            by_suffix.entry(basename).or_default().push(path.clone());
        }

        let raw_limit = pair_limit.saturating_add(1);
        let source_sql = format!(
            "SELECT DISTINCT source.file_path, e.to_path
             FROM edges e
             JOIN symbols source ON source.id = e.from_id
             WHERE e.kind = 'imports'
               AND source.language = 'cpp'
               AND e.to_name != '*'
               AND e.to_path IS NOT NULL
               AND e.to_path LIKE '%::*'
               {source_filter}
               AND (
                   ?2 IS NULL OR ?2 = 'root'
                   OR (?2 = 'file' AND source.file_path = ?1)
                   OR (
                       ?2 = 'directory'
                       AND substr(source.file_path, 1, length(?1) + 1) = ?1 || '/'
                   )
               )
             ORDER BY source.file_path, e.to_path
             LIMIT ?3"
        );
        let mut source_stmt = self.conn.prepare(&source_sql)?;
        let mut raw: Vec<(String, String)> = source_stmt
            .query_map(params![scope_path, scope_kind, raw_limit as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<SqlResult<_>>()?;
        let raw_truncated = raw.len() > pair_limit;
        raw.truncate(pair_limit);

        let mut pairs = std::collections::BTreeSet::new();
        for (source, encoded_include) in raw {
            let include = encoded_include
                .strip_suffix("::*")
                .unwrap_or(&encoded_include)
                .replace('\\', "/");
            let mut resolved = std::collections::BTreeSet::new();

            for path in cpp_include_exact_candidates(&source, &include)
                .into_iter()
                .flatten()
            {
                if target_set.contains(&path) {
                    resolved.insert(path);
                }
            }

            // Project include roots are not available to the syntactic
            // indexer. Fall back deterministically to matching suffixes; this
            // deliberately over-approximates when several headers share a
            // basename, while still preserving the actual target file path.
            if resolved.is_empty() {
                let lower = include.to_ascii_lowercase();
                let basename = lower.rsplit('/').next().unwrap_or(&lower);
                if let Some(candidates) = by_suffix.get(basename) {
                    for candidate in candidates {
                        let candidate_lower = candidate.to_ascii_lowercase();
                        if !lower.contains('/')
                            || candidate_lower == lower
                            || candidate_lower.ends_with(&format!("/{lower}"))
                        {
                            resolved.insert(candidate.clone());
                        }
                    }
                }
            }

            for target in resolved {
                if source != target {
                    pairs.insert((source.clone(), target));
                }
            }
        }

        let pair_truncated = pairs.len() > pair_limit;
        if pair_truncated {
            pairs = pairs.into_iter().take(pair_limit).collect();
        }
        Ok((pairs, raw_truncated || pair_truncated))
    }

    #[cfg(test)]
    pub(crate) fn replace_project_history(
        &mut self,
        entries: &[ProjectHistoryEntry],
    ) -> SqlResult<()> {
        self.replace_project_history_snapshot(entries, 0, false, "")
    }

    /// Replace the derived history rows and their inventory contract in one
    /// transaction. Readers can therefore never observe a new FTS corpus with
    /// the previous freshness token (or the reverse).
    pub(crate) fn replace_project_history_snapshot(
        &mut self,
        entries: &[ProjectHistoryEntry],
        skipped: u32,
        truncated: bool,
        inventory_token: &str,
    ) -> SqlResult<()> {
        let mut sections = Vec::new();
        let mut sections_truncated = false;
        let mut documents_indexed = 0usize;
        for entry in entries {
            let (document_sections, document_truncated) = crate::document_sections::split(entry);
            sections_truncated |= document_truncated;
            if sections.len() + document_sections.len()
                > crate::document_sections::MAX_SECTIONS_TOTAL
            {
                sections_truncated = true;
                break;
            }
            sections.extend(document_sections);
            documents_indexed += 1;
        }
        let extracted_claims = entries
            .iter()
            .find(|entry| entry.path == "CONTEXT.md")
            .map(|entry| crate::project_claims::extract(&sections, &entry.body))
            .unwrap_or_default();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM project_claim", [])?;
        tx.execute("DELETE FROM project_evidence", [])?;
        tx.execute("DELETE FROM project_history_fts", [])?;
        tx.execute("DELETE FROM document_section_fts", [])?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO project_history_fts(path, kind, title, body)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for entry in entries {
                stmt.execute(params![entry.path, entry.kind, entry.title, entry.body])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT INTO document_section_fts \
                 (path, kind, section_id, heading, start_line, end_line, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for section in &sections {
                stmt.execute(params![
                    section.path,
                    section.kind,
                    section.id,
                    section.heading,
                    section.start_line as i64,
                    section.end_line as i64,
                    section.body,
                ])?;
            }
        }
        {
            let mut evidence = tx.prepare(
                "INSERT INTO project_evidence \
                 (id, section_id, source_path, source_line, record_digest, \
                  source_file_digest, extractor_version) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            let mut claims = tx.prepare(
                "INSERT INTO project_claim \
                 (id, kind, statement, status, source_status, review_status, evidence_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for claim in &extracted_claims.candidates {
                evidence.execute(params![
                    claim.evidence_id,
                    claim.section_id,
                    claim.source_path,
                    claim.source_line,
                    claim.record_digest,
                    claim.source_file_digest,
                    claim.extractor_version,
                ])?;
                claims.execute(params![
                    claim.id,
                    claim.kind,
                    claim.statement,
                    claim.status,
                    claim.source_status,
                    claim.review_status,
                    claim.evidence_id,
                ])?;
            }
        }
        // Engram rows were once indexed here. Lessons are now read from the
        // Markdown on every request, so the old rows and counters are dropped
        // here, the next time project history is indexed. Until then they
        // sit unused, because no reader looks at them.
        tx.execute_batch(
            "DROP TABLE IF EXISTS engram_triggers; \
             DROP TABLE IF EXISTS engram_anchors; \
             DROP TABLE IF EXISTS engram_entries; \
             DELETE FROM meta WHERE key IN ('engram_index_version', \
             'engram_omitted_secret', 'engram_invalid_entries', \
             'engram_invalid_anchors', 'engram_truncated');",
        )?;
        for (key, value) in [
            ("project_history_skipped", skipped.to_string()),
            (
                "project_history_truncated",
                if truncated { "true" } else { "false" }.to_string(),
            ),
            (
                "project_history_inventory_token",
                inventory_token.to_string(),
            ),
            (
                "document_sections_truncated",
                if sections_truncated { "true" } else { "false" }.to_string(),
            ),
            ("document_sections_indexed", sections.len().to_string()),
            ("document_files_indexed", documents_indexed.to_string()),
            (
                "document_section_extractor_version",
                crate::document_sections::EXTRACTOR_VERSION.to_string(),
            ),
            (
                "project_claim_extractor_version",
                crate::project_claims::EXTRACTOR_VERSION.to_string(),
            ),
            (
                "project_claim_candidates_indexed",
                extracted_claims.candidates.len().to_string(),
            ),
            (
                "project_claim_candidates_omitted",
                extracted_claims.omitted.to_string(),
            ),
        ] {
            tx.execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()
    }

    pub fn search_document_sections(
        &self,
        query: &str,
        top: u32,
    ) -> SqlResult<Vec<DocumentSectionHit>> {
        let normalized = crate::fts::query(query.trim());
        let query = normalized.as_ref();
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT path, kind, section_id, heading,
                    CAST(start_line AS INTEGER), CAST(end_line AS INTEGER),
                    snippet(document_section_fts, 6, '«', '»', '…', 20),
                    bm25(document_section_fts) AS score
             FROM document_section_fts
             WHERE document_section_fts MATCH ?1
             ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query.trim(), top], |row| {
            Ok(DocumentSectionHit {
                path: row.get(0)?,
                kind: row.get(1)?,
                section_id: row.get(2)?,
                heading: row.get(3)?,
                start_line: row.get::<_, i64>(4)? as u32,
                end_line: row.get::<_, i64>(5)? as u32,
                excerpt: row.get(6)?,
                score: row.get(7)?,
            })
        })?;
        rows.collect()
    }

    pub(crate) fn search_document_sections_bounded(
        &self,
        query: &str,
        top: u32,
    ) -> SqlResult<(u32, Vec<DocumentSectionHit>)> {
        let normalized = crate::fts::query(query.trim());
        let query = normalized.as_ref();
        if query.trim().is_empty() {
            return Ok((0, Vec::new()));
        }
        let total = self.conn.query_row(
            "SELECT COUNT(*) FROM document_section_fts WHERE document_section_fts MATCH ?1",
            params![query.trim()],
            |row| row.get(0),
        )?;
        Ok((total, self.search_document_sections(query, top)?))
    }

    /// A source-backed project profile projection from root CONTEXT.md only.
    /// Other documentation stays in mmcg_docs. All text remains unreviewed.
    /// Scan the bounded CONTEXT.md section corpus before applying the safe-row
    /// page size, so unsafe rows cannot hide later safe sections.
    pub fn project_context_sections(
        &self,
        query: Option<&str>,
        top: u32,
    ) -> SqlResult<(u32, u32, u32, Vec<ProjectContextSection>)> {
        let indexed_sections: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM document_section_fts WHERE path = 'CONTEXT.md'",
            [],
            |row| row.get(0),
        )?;
        let Some(query) = query.filter(|query| !query.trim().is_empty()) else {
            let mut stmt = self.conn.prepare(
                "SELECT section_id, heading, CAST(start_line AS INTEGER), CAST(end_line AS INTEGER), \
                 substr(body, 1, 401), CASE WHEN length(body) > 400 THEN 1 ELSE 0 END, body \
                 FROM document_section_fts WHERE path = 'CONTEXT.md' \
                 ORDER BY CAST(start_line AS INTEGER) LIMIT ?1",
            )?;
            let rows = stmt.query_map(
                params![crate::document_sections::MAX_SECTIONS_PER_DOCUMENT as u32],
                project_context_section_row,
            )?;
            let (unsafe_omitted, observed) = safe_project_context_sections(rows, top)?;
            return Ok((indexed_sections, indexed_sections, unsafe_omitted, observed));
        };
        let normalized = crate::fts::query(query);
        let query = normalized.as_ref();
        let total: u32 = self.conn.query_row(
            "SELECT COUNT(*) FROM document_section_fts \
             WHERE document_section_fts MATCH ?1 AND path = 'CONTEXT.md'",
            params![query],
            |row| row.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT section_id, heading, CAST(start_line AS INTEGER), CAST(end_line AS INTEGER), \
             substr(snippet(document_section_fts, 6, '', '', '…', 20), 1, 401), \
             CASE WHEN length(body) > 400 THEN 1 ELSE 0 END, body \
             FROM document_section_fts \
             WHERE document_section_fts MATCH ?1 AND path = 'CONTEXT.md' \
             ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![
                query,
                crate::document_sections::MAX_SECTIONS_PER_DOCUMENT as u32
            ],
            project_context_section_row,
        )?;
        let (unsafe_omitted, observed) = safe_project_context_sections(rows, top)?;
        Ok((indexed_sections, total, unsafe_omitted, observed))
    }

    /// Explicit decision-log records are derived candidates, not reviewed
    /// guidance. A missing extractor-version meta value means an older index.
    pub fn project_claim_candidates(
        &self,
        query: Option<&str>,
        top: u32,
    ) -> SqlResult<(u32, Vec<crate::project_claims::ProjectClaimCandidate>)> {
        fn row(row: &rusqlite::Row<'_>) -> SqlResult<crate::project_claims::ProjectClaimCandidate> {
            let source_path: String = row.get(8)?;
            let source_line = row.get::<_, i64>(9)? as u32;
            Ok(crate::project_claims::ProjectClaimCandidate {
                id: row.get(0)?,
                kind: row.get(1)?,
                statement: row.get(2)?,
                status: row.get(3)?,
                source_status: row.get(4)?,
                review_status: row.get(5)?,
                evidence_id: row.get(6)?,
                section_id: row.get(7)?,
                source_citation: format!("{source_path}:{source_line}"),
                source_path,
                source_line,
                record_digest: row.get(10)?,
                source_file_digest: row.get(11)?,
                extractor_version: row.get(12)?,
            })
        }
        let Some(query) = query.filter(|query| !query.trim().is_empty()) else {
            let total = self
                .conn
                .query_row("SELECT COUNT(*) FROM project_claim", [], |row| row.get(0))?;
            let mut stmt = self.conn.prepare(
                "SELECT c.id, c.kind, c.statement, c.status, c.source_status, c.review_status, \
                 e.id, e.section_id, e.source_path, e.source_line, e.record_digest, \
                 e.source_file_digest, e.extractor_version \
                 FROM project_claim c JOIN project_evidence e ON e.id = c.evidence_id \
                 ORDER BY e.source_line LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![top], row)?;
            return Ok((total, rows.collect::<SqlResult<_>>()?));
        };
        let normalized = crate::fts::query(query);
        let query = normalized.as_ref();
        let total = self.conn.query_row(
            "SELECT COUNT(*) FROM project_claim c \
             JOIN project_evidence e ON e.id = c.evidence_id \
             JOIN document_section_fts d ON d.section_id = e.section_id \
             WHERE d.path = 'CONTEXT.md' AND document_section_fts MATCH ?1",
            params![query],
            |row| row.get(0),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT c.id, c.kind, c.statement, c.status, c.source_status, c.review_status, \
             e.id, e.section_id, e.source_path, e.source_line, e.record_digest, \
             e.source_file_digest, e.extractor_version \
             FROM project_claim c JOIN project_evidence e ON e.id = c.evidence_id \
             JOIN document_section_fts d ON d.section_id = e.section_id \
             WHERE d.path = 'CONTEXT.md' AND document_section_fts MATCH ?1 \
             ORDER BY e.source_line LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![query, top], row)?;
        Ok((total, rows.collect::<SqlResult<_>>()?))
    }

    /// Return groups of at least `min_size` files that import one another.
    /// Self-imports are excluded, so a group needs at least two files.
    ///
    /// C/C++ includes resolve by exact path, source-relative path, then suffix.
    /// `using` declarations add no file dependencies. Other languages match
    /// names within a language family, so unrelated definitions can add a cycle.
    ///
    /// Above [`DEPENDENCY_CYCLE_PAIR_LIMIT`] pairs, return an empty list and
    /// `true`. The same limit applies to C/C++ include paths before resolution.
    /// A partial graph can split or hide cycles.
    pub fn dependency_cycles(
        &self,
        language: Option<&str>,
        min_size: usize,
    ) -> SqlResult<(Vec<Vec<String>>, bool)> {
        // A file can define the same name many times. Joining each definition
        // would multiply the rows without adding any new file pairs.
        let mut stmt = self.conn.prepare(concat!(
            "WITH to_files AS (
                 SELECT DISTINCT name, file_path, language
                 FROM symbols
                 WHERE (?1 IS NULL OR language = ?1)
             )
             SELECT DISTINCT
                s_from.file_path AS from_file,
                t.file_path      AS to_file
             FROM edges e
             JOIN symbols s_from ON s_from.id = e.from_id
             JOIN to_files t     ON t.name = e.to_name
             WHERE e.kind = 'imports'
               AND s_from.file_path != t.file_path
               AND (?1 IS NULL OR s_from.language = ?1)
               AND (s_from.language IS NULL OR s_from.language != 'cpp')
               AND ",
            import_family!("s_from.language"),
            " IS ",
            import_family!("t.language"),
            "
             ORDER BY from_file, to_file
             LIMIT ?2",
        ))?;
        let cap = DEPENDENCY_CYCLE_PAIR_LIMIT;
        let rows = stmt.query_map(params![language, (cap + 1) as i64], |r| {
            let from: String = r.get(0)?;
            let to: String = r.get(1)?;
            Ok((from, to))
        })?;
        let generic_pairs: Vec<(String, String)> = rows.collect::<SqlResult<_>>()?;
        let generic_truncated = generic_pairs.len() > cap;
        let (cpp_pairs, cpp_truncated) = if language.is_none_or(|value| value == "cpp") {
            self.cpp_include_pairs(None, cap, false)?
        } else {
            (std::collections::BTreeSet::new(), false)
        };
        let mut pairs: std::collections::BTreeSet<(String, String)> =
            generic_pairs.into_iter().take(cap).collect();
        pairs.extend(cpp_pairs);
        if generic_truncated || cpp_truncated || pairs.len() > cap {
            return Ok((Vec::new(), true));
        }

        let mut adj: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for (from, to) in pairs {
            adj.entry(from).or_default().push(to);
        }

        let min_size = min_size.max(2);
        let mut out = tarjan_scc(&adj);
        out.retain(|component| component.len() >= min_size);
        out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        Ok((out, false))
    }

    /// Sorted task roots that belong to a nontrivial file import cycle.
    /// Searches keep root provenance separate and stop only on a witness or a
    /// fully exhausted direction. Any resource limit discards partial members.
    pub fn dependency_cycle_members(&self, files: &[String]) -> SqlResult<(Vec<String>, bool)> {
        if files.is_empty() {
            return Ok((Vec::new(), false));
        }
        let result = self.with_local_work_budget(self.remaining_work_budget(), || {
            self.with_local_work_budget(
                WorkBudget {
                    deadline: Some(Duration::from_secs(10)),
                    op_ticks: Some(250_000),
                },
                || {
                    let transaction = if self.conn.is_autocommit() {
                        Some(self.conn.unchecked_transaction()?)
                    } else {
                        None
                    };
                    let result = self.dependency_cycle_members_inner(files);
                    if let Some(transaction) = transaction {
                        transaction.rollback()?;
                    }
                    result
                },
            )
        });
        match result {
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted)
                    && self.interrupt_source() != Some(InterruptSource::Cancel) =>
            {
                Ok((Vec::new(), true))
            }
            other => other,
        }
    }

    fn dependency_cycle_members_inner(&self, files: &[String]) -> SqlResult<(Vec<String>, bool)> {
        let mut search = CycleSearch::default();
        if files.len() > DEPENDENCY_CYCLE_FILE_LIMIT {
            return Ok((Vec::new(), true));
        }
        let mut roots = BTreeSet::new();
        for file in files {
            if self.work_interrupted() {
                return Err(Self::interrupted_error());
            }
            let Some(path) = search.retain(file) else {
                return Ok((Vec::new(), true));
            };
            roots.insert(path);
        }
        let mut members = Vec::new();
        for root in roots {
            let mut forward = BTreeSet::from([root.clone()]);
            let mut backward = forward.clone();
            let mut forward_queue = VecDeque::from([root.clone()]);
            let mut backward_queue = forward_queue.clone();
            let mut reverse_on_tie = false;
            while !forward_queue.is_empty() && !backward_queue.is_empty() {
                if self.work_interrupted() {
                    return Err(Self::interrupted_error());
                }
                let reverse = if backward_queue.len() == forward_queue.len() {
                    let reverse = reverse_on_tie;
                    reverse_on_tie = !reverse_on_tie;
                    reverse
                } else {
                    backward_queue.len() < forward_queue.len()
                };
                let (own, other, queue) = if reverse {
                    (&mut backward, &forward, &mut backward_queue)
                } else {
                    (&mut forward, &backward, &mut forward_queue)
                };
                let current = queue.pop_front().expect("nonempty search direction");
                let mut witnessed = false;
                self.dependency_cycle_neighbors(&current, reverse, &mut search, &mut |neighbor| {
                    // A return edge still proves a cycle when root is already visited.
                    if other.contains(&neighbor) {
                        witnessed = true;
                        return true;
                    }
                    if own.insert(neighbor.clone()) {
                        queue.push_back(neighbor);
                    }
                    false
                })?;
                if search.incomplete {
                    return Ok((Vec::new(), true));
                }
                if witnessed {
                    members.push(root.clone());
                    break;
                }
            }
        }
        if self.work_interrupted() {
            return Err(Self::interrupted_error());
        }
        drop(search);
        Ok((
            members.into_iter().map(|path| path.to_string()).collect(),
            false,
        ))
    }

    fn dependency_cycle_neighbors(
        &self,
        file: &str,
        reverse: bool,
        search: &mut CycleSearch,
        visit: &mut impl FnMut(Rc<str>) -> bool,
    ) -> SqlResult<()> {
        let sql = if reverse {
            concat!(
                "SELECT DISTINCT source.file_path
             FROM symbols target INDEXED BY idx_symbols_file
             CROSS JOIN edges e INDEXED BY idx_edges_to_name
             CROSS JOIN symbols source
             WHERE target.file_path = ?1 AND e.to_name = target.name
               AND source.id = e.from_id AND e.kind = 'imports'
               AND (source.language IS NULL OR source.language != 'cpp')
               AND source.file_path != target.file_path
               AND ",
                import_family!("source.language"),
                " IS ",
                import_family!("target.language"),
                "
             ORDER BY source.file_path"
            )
        } else {
            concat!(
                "SELECT DISTINCT target.file_path
             FROM symbols source INDEXED BY idx_symbols_file
             CROSS JOIN edges e INDEXED BY idx_edges_from
             CROSS JOIN symbols target INDEXED BY idx_symbols_name
             WHERE source.file_path = ?1 AND e.from_id = source.id
               AND target.name = e.to_name AND e.kind = 'imports'
               AND (source.language IS NULL OR source.language != 'cpp')
               AND source.file_path != target.file_path
               AND ",
                import_family!("source.language"),
                " IS ",
                import_family!("target.language"),
                "
             ORDER BY target.file_path"
            )
        };
        let mut statement = self.conn.prepare_cached(sql)?;
        let mut rows = statement.query(params![file])?;
        while let Some(row) = rows.next()? {
            if self.work_interrupted() {
                return Err(Self::interrupted_error());
            }
            if search.visit(row_text(row, 0)?, visit) {
                return Ok(());
            }
        }
        let is_cpp: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM symbols INDEXED BY idx_symbols_file
             WHERE file_path = ?1 AND language = 'cpp')",
            params![file],
            |row| row.get(0),
        )?;
        if !is_cpp {
            return Ok(());
        }
        if reverse {
            if search.cpp_reverse.is_none() {
                return self.dependency_cycle_reverse_includes(file, search, visit);
            }
            let basename = file.rsplit('/').next().unwrap_or(file).to_ascii_lowercase();
            let candidates = search
                .cpp_reverse
                .as_ref()
                .and_then(|lookup| lookup.get(basename.as_str()))
                .map_or(0, Vec::len);
            for index in 0..candidates {
                if self.work_interrupted() {
                    return Err(Self::interrupted_error());
                }
                if !search.step() {
                    return Ok(());
                }
                let Some((source, encoded)) = search
                    .cpp_reverse
                    .as_ref()
                    .and_then(|lookup| lookup.get(basename.as_str()))
                    .and_then(|bucket| bucket.get(index))
                    .cloned()
                else {
                    return self.dependency_cycle_reverse_includes(file, search, visit);
                };
                if self.dependency_cycle_include_targets(
                    &source,
                    &encoded,
                    search,
                    &mut |target, state| {
                        target == file && source.as_ref() != target && state.visit(&source, visit)
                    },
                )? {
                    return Ok(());
                }
                if search.cpp_reverse.is_none() {
                    // Cache eviction must not skip the remaining neighbors.
                    return self.dependency_cycle_reverse_includes(file, search, visit);
                }
            }
            return Ok(());
        }
        let cpp_sql = "SELECT DISTINCT source.file_path, e.to_path
             FROM symbols source INDEXED BY idx_symbols_file
             CROSS JOIN edges e INDEXED BY idx_edges_from
             WHERE source.file_path = ?1 AND e.from_id = source.id
               AND source.language = 'cpp' AND e.kind = 'imports'
               AND e.to_name != '*' AND e.to_path IS NOT NULL AND e.to_path LIKE '%::*'
             ORDER BY source.file_path, e.to_path";
        let mut statement = self.conn.prepare_cached(cpp_sql)?;
        let mut rows = statement.query(params![file])?;
        while let Some(row) = rows.next()? {
            if self.work_interrupted() {
                return Err(Self::interrupted_error());
            }
            // Raw include scans consume work too, including unresolved includes.
            if !search.step() {
                return Ok(());
            }
            let source = row_text(row, 0)?;
            let encoded = row_text(row, 1)?;
            if self.dependency_cycle_include_targets(
                source,
                encoded,
                search,
                &mut |target, state| source != target && state.visit(target, visit),
            )? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn dependency_cycle_reverse_includes(
        &self,
        file: &str,
        search: &mut CycleSearch,
        visit: &mut impl FnMut(Rc<str>) -> bool,
    ) -> SqlResult<()> {
        let basename = file.rsplit('/').next().unwrap_or(file).to_ascii_lowercase();
        if !search.cache_disabled {
            search.cpp_reverse = Some(CppReverseLookup::new());
        }
        let mut statement = self.conn.prepare_cached(
            "SELECT DISTINCT source.file_path, e.to_path
             FROM symbols source
             CROSS JOIN edges e INDEXED BY idx_edges_from
             WHERE e.from_id = source.id AND source.language = 'cpp'
               AND e.kind = 'imports' AND e.to_name != '*'
               AND e.to_path IS NOT NULL AND e.to_path LIKE '%::*'
             ORDER BY source.file_path, e.to_path",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            if self.work_interrupted() {
                return Err(Self::interrupted_error());
            }
            if !search.step() {
                search.discard_cache();
                return Ok(());
            }
            let source = row_text(row, 0)?;
            let encoded = row_text(row, 1)?;
            if source.len().saturating_add(encoded.len()) > DEPENDENCY_CYCLE_PATH_BYTES {
                search.incomplete = true;
                search.discard_cache();
                return Ok(());
            }
            let include = encoded
                .strip_suffix("::*")
                .unwrap_or(encoded)
                .replace('\\', "/");
            // Normalization may change the basename, so index exact and suffix candidates.
            let mut names = BTreeSet::new();
            for candidate in cpp_include_exact_candidates(source, &include)
                .iter()
                .flatten()
                .map(String::as_str)
                .chain(std::iter::once(include.as_str()))
            {
                names.insert(
                    candidate
                        .rsplit('/')
                        .next()
                        .unwrap_or(candidate)
                        .to_ascii_lowercase(),
                );
            }
            let matches = names.contains(&basename);
            if let (Some(source), Some(encoded)) =
                (search.cache_retain(source), search.cache_retain(encoded))
            {
                for name in names {
                    let Some(key) = search.cache_retain(&name) else {
                        break;
                    };
                    if let Some(lookup) = search.cpp_reverse.as_mut() {
                        lookup
                            .entry(key)
                            .or_default()
                            .push((source.clone(), encoded.clone()));
                    }
                }
            }
            // A witness may end this scan early. Only a complete lookup is reused.
            if matches
                && self.dependency_cycle_include_targets(
                    source,
                    encoded,
                    search,
                    &mut |target, state| {
                        target == file && source != target && state.visit(source, visit)
                    },
                )?
            {
                search.discard_cache();
                return Ok(());
            }
        }
        Ok(())
    }

    fn dependency_cycle_include_targets(
        &self,
        source: &str,
        encoded: &str,
        search: &mut CycleSearch,
        visit: &mut impl FnMut(&str, &mut CycleSearch) -> bool,
    ) -> SqlResult<bool> {
        // Bound borrowed database values before normalizing or copying them.
        if source.len().saturating_add(encoded.len()) > DEPENDENCY_CYCLE_PATH_BYTES {
            search.incomplete = true;
            return Ok(true);
        }
        let include = encoded
            .strip_suffix("::*")
            .unwrap_or(encoded)
            .replace('\\', "/");
        let candidates = cpp_include_exact_candidates(source, &include);
        let mut resolved = false;
        let mut previous = None;
        for candidate in candidates.iter().flatten() {
            if previous == Some(candidate) {
                continue;
            }
            previous = Some(candidate);
            let exists: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM symbols INDEXED BY idx_symbols_file
                 WHERE file_path = ?1 AND language = 'cpp')",
                params![candidate],
                |row| row.get(0),
            )?;
            if exists {
                resolved = true;
                if visit(candidate, search) {
                    return Ok(true);
                }
            }
        }
        if resolved {
            return Ok(false);
        }
        let lower = include.to_ascii_lowercase();
        let mut statement = self.conn.prepare_cached(
            "SELECT DISTINCT file_path FROM symbols WHERE language = 'cpp'
               AND (lower(file_path) = ?1
                    OR substr(lower(file_path), -length(?1) - 1) = '/' || ?1)
             ORDER BY file_path",
        )?;
        let mut rows = statement.query(params![lower])?;
        while let Some(row) = rows.next()? {
            if self.work_interrupted() {
                return Err(Self::interrupted_error());
            }
            let candidate = row_text(row, 0)?;
            if candidate.len() > DEPENDENCY_CYCLE_PATH_BYTES {
                search.incomplete = true;
                return Ok(true);
            }
            if !search.step() || visit(candidate, search) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Full-text retrieval over durable project-history artifacts. This method
    /// returns observed matches only; callers must not treat rank as confidence
    /// or infer causality from co-occurrence.
    pub fn search_project_history(
        &self,
        query: &str,
        kind: Option<&str>,
        top: u32,
    ) -> SqlResult<Vec<ProjectHistoryHit>> {
        let normalized = crate::fts::query(query.trim());
        let trimmed = normalized.as_ref();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let kind = kind.map(str::trim).filter(|value| !value.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT path,
                    kind,
                    title,
                    snippet(project_history_fts, 3, '«', '»', '…', 16) AS excerpt,
                    bm25(project_history_fts) AS score,
                    snippet(project_history_fts, 2, char(30), char(31), '…', 16)
                        AS title_evidence,
                    snippet(project_history_fts, 3, char(30), char(31), '…', 16)
                        AS body_evidence,
                    CASE WHEN instr(title, char(30)) > 0
                               OR instr(title, char(31)) > 0
                               OR instr(body, char(30)) > 0
                               OR instr(body, char(31)) > 0
                         THEN 1 ELSE 0 END AS evidence_marker_collision
             FROM project_history_fts
             WHERE project_history_fts MATCH ?1
               AND kind != 'documentation'
               AND (?2 IS NULL OR kind = ?2)
             ORDER BY rank
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![trimmed, kind, top], |row| {
            let title_evidence: String = row.get(5)?;
            let body_evidence: String = row.get(6)?;
            let marker_collision = row.get::<_, i64>(7)? != 0;
            Ok(ProjectHistoryHit {
                path: row.get(0)?,
                kind: row.get(1)?,
                title: row.get(2)?,
                excerpt: row.get(3)?,
                score: row.get(4)?,
                matched_terms: if marker_collision {
                    Vec::new()
                } else {
                    highlighted_fts_terms([&title_evidence, &body_evidence])
                },
            })
        })?;
        rows.collect()
    }

    /// Return a bounded result page plus the exact number of FTS matches in
    /// the currently indexed history corpus. Corpus admission and freshness
    /// remain separate concerns reported by the query layer.
    pub(crate) fn search_project_history_bounded(
        &self,
        query: &str,
        kind: Option<&str>,
        top: u32,
    ) -> SqlResult<CountedProjectHistoryHits> {
        let normalized = crate::fts::query(query.trim());
        let trimmed = normalized.as_ref();
        if trimmed.is_empty() {
            return Ok((0, Vec::new()));
        }
        let kind = kind.map(str::trim).filter(|value| !value.is_empty());
        let total = self.conn.query_row(
            "SELECT COUNT(*)
             FROM project_history_fts
             WHERE project_history_fts MATCH ?1
               AND kind != 'documentation'
               AND (?2 IS NULL OR kind = ?2)",
            params![trimmed, kind],
            |row| row.get(0),
        )?;
        let hits = self.search_project_history(trimmed, kind, top)?;
        Ok((total, hits))
    }

    #[cfg(test)]
    pub(crate) fn search_concepts(
        &self,
        match_query: &str,
        top: u32,
    ) -> SqlResult<Vec<ConceptStoreHit>> {
        self.search_concepts_with_tests(match_query, top, true)
    }

    fn search_concepts_with_tests(
        &self,
        match_query: &str,
        top: u32,
        include_tests: bool,
    ) -> SqlResult<Vec<ConceptStoreHit>> {
        let runtime_filter = concept_test_filter(include_tests);
        let mut statement = self.conn.prepare(&format!(
            "SELECT {CONCEPT_HIT_COLUMNS}, 0 AS matched_term_mask
             FROM symbol_concepts_fts
             JOIN symbol_concepts c ON c.symbol_id = symbol_concepts_fts.rowid
             JOIN symbols s ON s.id = c.symbol_id
             WHERE symbol_concepts_fts MATCH ?1 AND {runtime_filter}
             ORDER BY score ASC,
                      c.path_sort COLLATE BINARY ASC,
                      s.line_start ASC,
                      s.kind COLLATE BINARY ASC,
                      s.name COLLATE BINARY ASC,
                      s.id ASC
            LIMIT ?2"
        ))?;
        let rows = statement.query_map(params![match_query, top], concept_store_hit)?;
        rows.collect()
    }

    pub(crate) fn search_concepts_bounded(
        &self,
        match_query: &str,
        top: u32,
        include_tests: bool,
    ) -> SqlResult<(u32, Vec<ConceptStoreHit>)> {
        // FTS5 does not allow bm25() in the same SELECT as a window aggregate.
        // The query layer holds one read snapshot across this exact count and
        // the ranked page, so both values still describe one corpus revision.
        let runtime_filter = concept_test_filter(include_tests);
        let total = self.conn.query_row(
            &format!(
                "SELECT COUNT(*)
             FROM symbol_concepts_fts
             JOIN symbol_concepts c ON c.symbol_id = symbol_concepts_fts.rowid
             JOIN symbols s ON s.id = c.symbol_id
             WHERE symbol_concepts_fts MATCH ?1 AND {runtime_filter}"
            ),
            [match_query],
            |row| row.get(0),
        )?;
        let hits = self.search_concepts_with_tests(match_query, top, include_tests)?;
        Ok((total, hits))
    }

    pub(crate) fn concept_review_symbols(
        &self,
        include_tests: bool,
        limit: usize,
    ) -> SqlResult<(u32, Vec<ConceptReviewSymbol>)> {
        let total = self.symbol_count()?;
        let runtime_filter = concept_test_filter(include_tests);
        let mut statement = self.conn.prepare(&format!(
            "SELECT {SYMBOL_COLS_S}, COALESCE(s.language, 'unknown'),
                    COALESCE(c.name_search, ''), COALESCE(c.path_search, ''),
                    COALESCE(c.signature_search, ''), COALESCE(c.documentation_search, ''),
                    CASE WHEN {runtime_filter} THEN 1 ELSE 0 END
             FROM symbols s LEFT JOIN symbol_concepts c ON c.symbol_id = s.id
             ORDER BY s.file_path COLLATE BINARY, s.line_start, s.line_end,
                      s.kind COLLATE BINARY, s.name COLLATE BINARY, s.id
             LIMIT ?1"
        ))?;
        let rows = statement.query_map([limit.clamp(1, 20_000) as i64], |row| {
            Ok(ConceptReviewSymbol {
                symbol: Self::row_to_symbol(row)?,
                language: row.get(9)?,
                name_search: row.get(10)?,
                path_search: row.get(11)?,
                signature_search: row.get(12)?,
                documentation_search: row.get(13)?,
                eligible: row.get(14)?,
            })
        })?;
        Ok((total, rows.collect::<SqlResult<Vec<_>>>()?))
    }

    pub(crate) fn search_concepts_partial_bounded(
        &self,
        terms: &[String],
        ranking_term_mask: u32,
        minimum_matched_terms: u32,
        minimum_ranking_terms: u32,
        top: u32,
        include_tests: bool,
    ) -> SqlResult<(u32, Vec<ConceptStoreHit>)> {
        if !(3..=16).contains(&terms.len())
            || minimum_matched_terms < 2
            || minimum_matched_terms as usize > terms.len()
            || minimum_ranking_terms > minimum_matched_terms
            || ranking_term_mask.count_ones() < minimum_ranking_terms
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let quoted = terms
            .iter()
            .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
            .collect::<Vec<_>>();
        let mut parameters = vec![
            SqlValue::Text(quoted.join(" OR ")),
            SqlValue::Integer(i64::from(minimum_matched_terms)),
            SqlValue::Integer(i64::from(top)),
            SqlValue::Integer(i64::from(ranking_term_mask)),
            SqlValue::Integer(i64::from(minimum_ranking_terms)),
        ];
        parameters.extend(quoted.into_iter().map(SqlValue::Text));
        let term_queries = (0..terms.len())
            .map(|index| {
                format!(
                    "SELECT rowid, {index} AS term_index FROM symbol_concepts_fts
                     WHERE symbol_concepts_fts MATCH ?{}",
                    index + 6
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let qualified = format!(
            "WITH term_matches AS ({term_queries}),
             qualified AS (
                 SELECT rowid, COUNT(*) AS matched_term_count,
                        SUM(CASE WHEN (?4 & (1 << term_index)) != 0 THEN 1 ELSE 0 END)
                            AS ranked_term_count,
                        SUM(1 << term_index) AS matched_term_mask
                 FROM term_matches GROUP BY rowid
                 HAVING COUNT(*) >= ?2 AND ranked_term_count >= ?5
             )"
        );
        let runtime_filter = concept_test_filter(include_tests);
        // Count the same qualified corpus as the ranked page, before LIMIT.
        // Every MATCH uses the serving connection's work budget and snapshot.
        let total = self.conn.query_row(
            &format!(
                "{qualified} SELECT COUNT(*) FROM qualified q
                 JOIN symbol_concepts c ON c.symbol_id = q.rowid
                 JOIN symbols s ON s.id = c.symbol_id WHERE {runtime_filter}"
            ),
            rusqlite::params_from_iter(&parameters),
            |row| row.get(0),
        )?;
        if total == 0 {
            return Ok((0, Vec::new()));
        }
        let mut statement = self.conn.prepare(&format!(
            "{qualified}
             SELECT {CONCEPT_HIT_COLUMNS}, q.matched_term_mask
             FROM symbol_concepts_fts
             JOIN qualified q ON q.rowid = symbol_concepts_fts.rowid
             JOIN symbol_concepts c ON c.symbol_id = q.rowid
             JOIN symbols s ON s.id = c.symbol_id
             WHERE symbol_concepts_fts MATCH ?1 AND {runtime_filter}
             ORDER BY q.ranked_term_count DESC, q.matched_term_count DESC, score ASC,
                      c.path_sort COLLATE BINARY ASC, s.line_start ASC,
                      s.kind COLLATE BINARY ASC, s.name COLLATE BINARY ASC, s.id ASC
             LIMIT ?3"
        ))?;
        let hits = statement
            .query_map(rusqlite::params_from_iter(&parameters), concept_store_hit)?
            .collect::<SqlResult<Vec<_>>>()?;
        Ok((total, hits))
    }

    /// Deterministic bounded read of the derived project-history corpus for
    /// local evidence correlation. Markdown remains authoritative.
    pub fn project_history_entries_bounded(
        &self,
        limit: usize,
        byte_limit: usize,
    ) -> SqlResult<(Vec<ProjectHistoryEntry>, bool)> {
        let query_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT path, kind, title, body
             FROM project_history_fts
             ORDER BY path, kind, title
             LIMIT ?1",
        )?;
        let mut rows = stmt.query(params![query_limit])?;
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        while let Some(row) = rows.next()? {
            if entries.len() >= limit {
                truncated = true;
                break;
            }
            let entry = ProjectHistoryEntry {
                path: row.get(0)?,
                kind: row.get(1)?,
                title: row.get(2)?,
                body: row.get(3)?,
            };
            let entry_bytes = entry
                .path
                .len()
                .saturating_add(entry.kind.len())
                .saturating_add(entry.title.len())
                .saturating_add(entry.body.len());
            if entry_bytes > byte_limit.saturating_sub(bytes) {
                truncated = true;
                break;
            }
            bytes = bytes.saturating_add(entry_bytes);
            entries.push(entry);
        }
        Ok((entries, truncated))
    }

    pub fn project_history_count(&self) -> SqlResult<u32> {
        self.conn
            .query_row("SELECT COUNT(*) FROM project_history_fts", [], |row| {
                row.get(0)
            })
    }

    /// Indexed file snapshots whose stored source mtime is inside the inclusive
    /// millisecond interval. Backs `mmcg_recent_changes`; `indexed_at` is a
    /// legacy column name and does not record when the indexer ran.
    pub fn files_with_mtime_between(
        &self,
        start_unix_ms: i64,
        end_unix_ms: i64,
    ) -> SqlResult<Vec<FileEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, indexed_at, symbol_count FROM files
             WHERE indexed_at >= ?1 AND indexed_at <= ?2
             ORDER BY indexed_at DESC, path",
        )?;
        let rows = stmt.query_map(params![start_unix_ms, end_unix_ms], |r| {
            Ok(FileEntry {
                path: r.get(0)?,
                indexed_at: r.get(1)?,
                symbol_count: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub(crate) fn files_with_mtime_between_bounded(
        &self,
        start_unix_ms: i64,
        end_unix_ms: i64,
        limit: usize,
    ) -> SqlResult<(u32, Vec<FileEntry>)> {
        let mut stmt = self.conn.prepare(
            "WITH matching AS (
                 SELECT path, indexed_at, symbol_count FROM files
                 WHERE indexed_at >= ?1 AND indexed_at <= ?2
             )
             SELECT path, indexed_at, symbol_count, COUNT(*) OVER() AS total
             FROM matching
             ORDER BY indexed_at DESC, path
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                start_unix_ms,
                end_unix_ms,
                i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok((
                    FileEntry {
                        path: row.get(0)?,
                        indexed_at: row.get(1)?,
                        symbol_count: row.get(2)?,
                    },
                    row.get::<_, i64>(3)?,
                ))
            },
        )?;
        let mut total = 0;
        let mut files = Vec::with_capacity(limit);
        for row in rows {
            let (file, row_total) = row?;
            total = row_total;
            files.push(file);
        }
        Ok((total.clamp(0, i64::from(u32::MAX)) as u32, files))
    }

    /// Files indexed under a literal path prefix (None = everything). SQL
    /// wildcard characters have no special meaning. Optional `language` filter
    /// uses EXISTS on symbols (language lives there, not on files). When set,
    /// zero-symbol files are excluded — a no-op in practice, since every indexed
    /// file has at least the synthetic `<module>` symbol.
    pub fn files_under(
        &self,
        prefix: Option<&str>,
        language: Option<&str>,
    ) -> SqlResult<Vec<FileEntry>> {
        self.files_under_rows(prefix, language, None)
            .map(|(_, files)| files)
    }

    /// Bounded variant of [`Store::files_under`] with an exact filtered total.
    pub(crate) fn files_under_bounded(
        &self,
        prefix: Option<&str>,
        language: Option<&str>,
        limit: usize,
    ) -> SqlResult<(u32, Vec<FileEntry>)> {
        self.files_under_rows(prefix, language, Some(limit))
    }

    fn files_under_rows(
        &self,
        prefix: Option<&str>,
        language: Option<&str>,
        limit: Option<usize>,
    ) -> SqlResult<(u32, Vec<FileEntry>)> {
        let mut stmt = self.conn.prepare(
            "WITH matching AS (
                 SELECT f.path, f.indexed_at, f.symbol_count FROM files f
                 WHERE (?1 IS NULL OR substr(f.path, 1, length(?1)) = ?1)
                   AND (?2 IS NULL OR EXISTS (
                           SELECT 1 FROM symbols s
                           WHERE s.file_path = f.path AND s.language = ?2 LIMIT 1
                       ))
             )
             SELECT path, indexed_at, symbol_count, COUNT(*) OVER() AS total
             FROM matching ORDER BY path
             LIMIT ?3",
        )?;
        let sql_limit = limit
            .map(|value| i64::try_from(value.max(1)).unwrap_or(i64::MAX))
            .unwrap_or(-1);
        let rows = stmt.query_map(params![prefix, language, sql_limit], |row| {
            Ok((
                FileEntry {
                    path: row.get(0)?,
                    indexed_at: row.get(1)?,
                    symbol_count: row.get(2)?,
                },
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut total = 0_i64;
        let mut files = Vec::with_capacity(limit.unwrap_or(0));
        for row in rows {
            let (file, row_total) = row?;
            total = row_total;
            if limit.is_none_or(|limit| files.len() < limit) {
                files.push(file);
            }
        }
        Ok((total.clamp(0, i64::from(u32::MAX)) as u32, files))
    }

    /// A stable bounded candidate export, including one overflow probe row.
    pub fn repo_map_symbols(&self) -> SqlResult<Vec<crate::repo_map::Symbol>> {
        let mut statement = self.conn.prepare(
            "SELECT file_path, name, kind, line_start, signature FROM symbols
             ORDER BY file_path, line_start, name, kind, signature LIMIT ?1",
        )?;
        let result = statement
            .query_map([crate::repo_map::MAX_SYMBOLS as i64 + 1], |row| {
                Ok(crate::repo_map::Symbol {
                    file: row.get(0)?,
                    name: row.get(1)?,
                    kind: row.get(2)?,
                    line: row.get(3)?,
                    signature: row.get(4)?,
                })
            })?
            .collect();
        result
    }

    /// Conservative name links for navigation; duplicate names within a language stay unresolved.
    pub fn repo_map_graph(&self) -> SqlResult<crate::repo_map::Graph> {
        let sql = format!(
            "WITH raw AS MATERIALIZED (
                 SELECT * FROM edges WHERE kind IN ('calls', 'references')
                 ORDER BY id LIMIT ?1
             ), targets AS MATERIALIZED (
                 SELECT id, file_path, line_start, name, kind, language,
                        COUNT(*) OVER (PARTITION BY name, language) AS matches
                 FROM symbols
             )
             SELECT caller.file_path, caller.line_start, caller.name, caller.kind,
                    target.file_path, target.line_start, target.name, target.kind
             FROM raw e JOIN symbols caller ON caller.id = e.from_id
             LEFT JOIN targets target ON target.name = e.to_name
                 AND target.language = caller.language AND target.matches = 1
                 AND ({EDGE_NAME_MATCH_SQL})
             ORDER BY e.id"
        );
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map([crate::repo_map::MAX_GRAPH_EDGES as i64 + 1], |row| {
            let from = crate::repo_map::Location {
                file: row.get(0)?,
                line: row.get(1)?,
                name: row.get(2)?,
                kind: row.get(3)?,
            };
            let to = row
                .get::<_, Option<String>>(4)?
                .map(|file| -> SqlResult<_> {
                    Ok(crate::repo_map::Location {
                        file,
                        line: row.get(5)?,
                        name: row.get(6)?,
                        kind: row.get(7)?,
                    })
                })
                .transpose()?;
            Ok((from, to))
        })?;
        let mut graph = crate::repo_map::Graph::default();
        for row in rows {
            let (from, to) = row?;
            graph.scanned_edges += 1;
            if let Some(to) = to {
                graph.edges.push((from, to));
            } else {
                graph.omitted_targets += 1;
            }
        }
        if graph.scanned_edges > crate::repo_map::MAX_GRAPH_EDGES {
            graph.overflow = true;
            graph.edges.clear();
        }
        Ok(graph)
    }

    /// All symbols defined in a given file, ordered by line.
    pub fn symbols_in_file(&self, file_path: &str) -> SqlResult<Vec<Symbol>> {
        self.symbols_in_file_rows(file_path, None)
            .map(|(_, symbols)| symbols)
    }

    pub(crate) fn symbols_in_file_bounded(
        &self,
        file_path: &str,
        limit: usize,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        self.symbols_in_file_rows(file_path, Some(limit))
    }

    /// Return a bounded, parent-before-child prefix for an outline tree.
    ///
    /// The recursive queue is ordered by a stable source path and capped in
    /// SQL, so callers never have to materialize the whole file just to emit a
    /// bounded tree. Missing or cross-file parents are treated as roots. The
    /// boolean reports whether a returned node hit the traversal depth limit
    /// while still having an indexed child in this file.
    pub(crate) fn outline_symbols_bounded(
        &self,
        file_path: &str,
        limit: usize,
        depth_limit: u32,
    ) -> SqlResult<(u32, Vec<Symbol>, bool)> {
        let total = self.conn.query_row(
            "SELECT COUNT(*) FROM symbols WHERE file_path = ?1",
            params![file_path],
            |row| row.get::<_, i64>(0),
        )?;
        let total = total.clamp(0, i64::from(u32::MAX)) as u32;
        let sql = format!(
            "WITH RECURSIVE tree(
                 id, name, kind, file_path, line_start, line_end, signature,
                 parent_id, decorators, sort_path, depth
             ) AS (
                 SELECT s.id, s.name, s.kind, s.file_path, s.line_start,
                        s.line_end, s.signature, NULL AS parent_id, s.decorators,
                        printf('%010d:%020d', s.line_start, s.id) AS sort_path,
                        0 AS depth
                 FROM symbols s INDEXED BY idx_symbols_file
                 WHERE s.file_path = ?1
                   AND (s.parent_id IS NULL OR NOT EXISTS (
                       SELECT 1 FROM symbols parent
                       WHERE parent.id = s.parent_id AND parent.file_path = ?1
                   ))
                 UNION ALL
                 SELECT child.id, child.name, child.kind, child.file_path,
                        child.line_start, child.line_end, child.signature,
                        child.parent_id, child.decorators,
                        tree.sort_path || '/' ||
                            printf('%010d:%020d', child.line_start, child.id)
                            AS sort_path,
                        tree.depth + 1 AS depth
                 FROM symbols child INDEXED BY idx_symbols_parent
                 JOIN tree ON child.parent_id = tree.id
                 WHERE child.file_path = ?1 AND tree.depth < ?2
                 ORDER BY sort_path
                 LIMIT ?3
             )
             SELECT {SYMBOL_COLS}, EXISTS (
                 SELECT 1 FROM tree boundary
                 JOIN symbols child ON child.parent_id = boundary.id
                 WHERE boundary.depth = ?2 AND child.file_path = ?1
             ) AS depth_limited
             FROM tree
             ORDER BY sort_path"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![
                file_path,
                i64::from(depth_limit),
                i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
            ],
            |row| Ok((Self::row_to_symbol(row)?, row.get::<_, bool>(9)?)),
        )?;
        let mut symbols = Vec::with_capacity(limit);
        let mut depth_limited = false;
        for row in rows {
            let (symbol, row_depth_limited) = row?;
            symbols.push(symbol);
            depth_limited |= row_depth_limited;
        }
        Ok((total, symbols, depth_limited))
    }

    fn symbols_in_file_rows(
        &self,
        file_path: &str,
        limit: Option<usize>,
    ) -> SqlResult<(u32, Vec<Symbol>)> {
        let matching_sql = format!(
            "WITH matching AS (
                 SELECT {SYMBOL_COLS} FROM symbols WHERE file_path = ?1
             )"
        );
        match limit {
            None => {
                let sql = format!(
                    "{matching_sql}
                     SELECT {SYMBOL_COLS} FROM matching
                     ORDER BY line_start, line_end, name, kind, id"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![file_path], Self::row_to_symbol)?;
                let symbols: Vec<_> = rows.collect::<SqlResult<_>>()?;
                let total = u32::try_from(symbols.len()).unwrap_or(u32::MAX);
                Ok((total, symbols))
            }
            Some(limit) => {
                let sql = format!(
                    "{matching_sql}
                     SELECT {SYMBOL_COLS}, COUNT(*) OVER() AS total FROM matching
                     ORDER BY line_start, line_end, name, kind, id
                     LIMIT ?2"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![file_path, i64::try_from(limit.max(1)).unwrap_or(i64::MAX)],
                    |row| Ok((Self::row_to_symbol(row)?, row.get::<_, i64>(9)?)),
                )?;
                let mut total = 0;
                let mut symbols = Vec::with_capacity(limit);
                for row in rows {
                    let (symbol, row_total) = row?;
                    total = row_total;
                    if symbols.len() < limit {
                        symbols.push(symbol);
                    }
                }
                Ok((total.clamp(0, i64::from(u32::MAX)) as u32, symbols))
            }
        }
    }

    /// Imports declared by a file. Returns (name, path, line).
    pub fn imports_of(&self, file_path: &str) -> SqlResult<Vec<(String, Option<String>, u32)>> {
        self.imports_of_rows(file_path, None)
            .map(|(_, imports)| imports)
    }

    pub(crate) fn imports_of_bounded(
        &self,
        file_path: &str,
        limit: usize,
    ) -> SqlResult<CountedImportRows> {
        self.imports_of_rows(file_path, Some(limit))
    }

    fn imports_of_rows(
        &self,
        file_path: &str,
        limit: Option<usize>,
    ) -> SqlResult<CountedImportRows> {
        let matching_sql = "WITH matching AS (
                 SELECT e.id AS edge_id, e.to_name, e.to_path, e.line
                 FROM edges e
                 JOIN symbols s ON s.id = e.from_id
                 WHERE s.file_path = ?1
                   AND s.kind = 'module'
                   AND e.kind = 'imports'
             )";
        match limit {
            None => {
                let sql = format!(
                    "{matching_sql}
                     SELECT to_name, to_path, line FROM matching
                     ORDER BY line, to_name, COALESCE(to_path, ''), edge_id"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![file_path], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, u32>(2)?,
                    ))
                })?;
                let imports: Vec<_> = rows.collect::<SqlResult<_>>()?;
                let total = u32::try_from(imports.len()).unwrap_or(u32::MAX);
                Ok((total, imports))
            }
            Some(limit) => {
                let sql = format!(
                    "{matching_sql}
                     SELECT to_name, to_path, line, COUNT(*) OVER() AS total
                     FROM matching
                     ORDER BY line, to_name, COALESCE(to_path, ''), edge_id
                     LIMIT ?2"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![file_path, i64::try_from(limit.max(1)).unwrap_or(i64::MAX)],
                    |row| {
                        Ok((
                            (
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, u32>(2)?,
                            ),
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )?;
                let mut total = 0;
                let mut imports = Vec::with_capacity(limit);
                for row in rows {
                    let (entry, row_total) = row?;
                    total = row_total;
                    if imports.len() < limit {
                        imports.push(entry);
                    }
                }
                Ok((total.clamp(0, i64::from(u32::MAX)) as u32, imports))
            }
        }
    }

    /// Files whose module imports the given name. Matches `to_name` (leaf
    /// binding). Optional `language` filter.
    pub fn imported_by_name(&self, name: &str, language: Option<&str>) -> SqlResult<Vec<String>> {
        self.imported_by_rows(name, language, false, None)
            .map(|(_, files)| files)
    }

    pub(crate) fn imported_by_name_bounded(
        &self,
        name: &str,
        language: Option<&str>,
        limit: usize,
    ) -> SqlResult<(u32, Vec<String>)> {
        self.imported_by_rows(name, language, false, Some(limit))
    }

    /// Files whose module imports exactly this fully-qualified path. Matches
    /// `to_path` precisely — use when the same leaf name is imported from
    /// multiple modules and you want only one. Optional `language` filter.
    pub fn imported_by_path(&self, path: &str, language: Option<&str>) -> SqlResult<Vec<String>> {
        self.imported_by_rows(path, language, true, None)
            .map(|(_, files)| files)
    }

    pub(crate) fn imported_by_path_bounded(
        &self,
        path: &str,
        language: Option<&str>,
        limit: usize,
    ) -> SqlResult<(u32, Vec<String>)> {
        self.imported_by_rows(path, language, true, Some(limit))
    }

    fn imported_by_rows(
        &self,
        query: &str,
        language: Option<&str>,
        match_path: bool,
        limit: Option<usize>,
    ) -> SqlResult<(u32, Vec<String>)> {
        let selector_column = if match_path { "e.to_path" } else { "e.to_name" };
        let matching_sql = format!(
            "WITH matching AS (
                 SELECT DISTINCT s.file_path
                 FROM edges e
                 JOIN symbols s ON s.id = e.from_id
                 WHERE e.kind = 'imports'
                   AND {selector_column} = ?1
                   AND s.kind = 'module'
                   AND (?2 IS NULL OR s.language = ?2)
             )"
        );
        match limit {
            None => {
                let sql =
                    format!("{matching_sql} SELECT file_path FROM matching ORDER BY file_path");
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params![query, language], |row| row.get(0))?;
                let files: Vec<_> = rows.collect::<SqlResult<_>>()?;
                let total = u32::try_from(files.len()).unwrap_or(u32::MAX);
                Ok((total, files))
            }
            Some(limit) => {
                let sql = format!(
                    "{matching_sql}
                     SELECT file_path, COUNT(*) OVER() AS total FROM matching
                     ORDER BY file_path
                     LIMIT ?3"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![
                        query,
                        language,
                        i64::try_from(limit.max(1)).unwrap_or(i64::MAX)
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                )?;
                let mut total = 0;
                let mut files = Vec::with_capacity(limit);
                for row in rows {
                    let (file, row_total) = row?;
                    total = row_total;
                    if files.len() < limit {
                        files.push(file);
                    }
                }
                Ok((total.clamp(0, i64::from(u32::MAX)) as u32, files))
            }
        }
    }

    /// Total symbol count (for status checks).
    pub fn symbol_count(&self) -> SqlResult<u32> {
        let count: u32 = self
            .conn
            .query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))?;
        Ok(count)
    }

    pub fn file_count(&self) -> SqlResult<u32> {
        let count: u32 = self
            .conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        Ok(count)
    }

    /// How many non-module symbols share this exact name — the over-approximation
    /// factor for name-resolved edges (`callers` / `impact`). High = results pool
    /// call sites across many same-named definitions.
    pub fn definition_count(&self, name: &str) -> SqlResult<u32> {
        self.definition_count_filtered(name, None)
    }

    pub(crate) fn definition_count_filtered(
        &self,
        name: &str,
        language: Option<&str>,
    ) -> SqlResult<u32> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM symbols
             WHERE name = ?1 AND kind != 'module'
               AND (?2 IS NULL OR language = ?2)",
            params![name, language],
            |r| r.get(0),
        )
    }

    fn row_to_symbol(r: &rusqlite::Row) -> SqlResult<Symbol> {
        Ok(Symbol {
            id: r.get(0)?,
            name: r.get(1)?,
            kind: r.get(2)?,
            file_path: r.get(3)?,
            line_start: r.get(4)?,
            line_end: r.get(5)?,
            signature: r.get(6)?,
            parent_id: r.get(7)?,
            decorators: r.get(8)?,
        })
    }
}

/// Tarjan's SCC algorithm — iterative form to avoid stack overflow on deep
/// import chains. O(V + E).
///
/// Returns every SCC including singletons; `dependency_cycles()` filters by
/// `min_size`. Nodes within an SCC are sorted lexicographically for determinism.
fn tarjan_scc(adj: &std::collections::BTreeMap<String, Vec<String>>) -> Vec<Vec<String>> {
    use std::collections::HashMap;

    // Intern node names → dense usize ids. Include edge-target-only nodes (no
    // outgoing edges but still belong to SCCs).
    let mut all_names: Vec<&str> = adj.keys().map(|s| s.as_str()).collect();
    for vs in adj.values() {
        for v in vs {
            all_names.push(v.as_str());
        }
    }
    all_names.sort();
    all_names.dedup();

    let mut name_to_id: HashMap<&str, usize> = HashMap::new();
    let mut id_to_name: Vec<&str> = Vec::with_capacity(all_names.len());
    for name in &all_names {
        name_to_id.insert(*name, id_to_name.len());
        id_to_name.push(*name);
    }
    let n = id_to_name.len();

    let mut succ: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (from, tos) in adj {
        let f = name_to_id[from.as_str()];
        for to in tos {
            succ[f].push(name_to_id[to.as_str()]);
        }
    }

    // Iterative Tarjan via explicit work stack.
    let mut index: Vec<i64> = vec![-1; n];
    let mut lowlink: Vec<i64> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut next_index: i64 = 0;
    let mut sccs: Vec<Vec<String>> = Vec::new();

    // Work stack: each frame is a node plus its successor-iteration position.
    enum Action {
        Enter(usize),
        Resume(usize, usize),
    }
    let mut work: Vec<Action> = Vec::new();

    for start in 0..n {
        if index[start] >= 0 {
            continue;
        }
        work.push(Action::Enter(start));
        while let Some(action) = work.pop() {
            match action {
                Action::Enter(v) => {
                    index[v] = next_index;
                    lowlink[v] = next_index;
                    next_index += 1;
                    stack.push(v);
                    on_stack[v] = true;
                    work.push(Action::Resume(v, 0));
                }
                Action::Resume(v, i) => {
                    if i < succ[v].len() {
                        let w = succ[v][i];
                        // Re-queue at i+1 to resume after w finishes.
                        work.push(Action::Resume(v, i + 1));
                        if index[w] < 0 {
                            work.push(Action::Enter(w));
                        } else if on_stack[w] {
                            lowlink[v] = lowlink[v].min(index[w]);
                        }
                    } else {
                        // Successors done — propagate lowlink to parent (the next
                        // Resume on the work stack, if any).
                        if let Some(Action::Resume(parent, _)) = work.last() {
                            let p = *parent;
                            lowlink[p] = lowlink[p].min(lowlink[v]);
                        }
                        if lowlink[v] == index[v] {
                            let mut component: Vec<String> = Vec::new();
                            loop {
                                let w = stack.pop().expect("stack non-empty");
                                on_stack[w] = false;
                                component.push(id_to_name[w].to_string());
                                if w == v {
                                    break;
                                }
                            }
                            component.sort();
                            sccs.push(component);
                        }
                    }
                }
            }
        }
    }
    sccs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_map_graph_keeps_unique_same_language_links_and_omits_ambiguous_or_incompatible_targets()
    {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("graph.db")).unwrap();
        store.conn.execute_batch(
            "INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end) VALUES
                (1, 'seed', 'function', 'src/a.rs', 'rust', 1, 1),
                (2, 'target', 'function', 'src/b.rs', 'rust', 2, 2),
                (3, 'target', 'function', 'src/b.py', 'python', 3, 3),
                (4, 'duplicate', 'function', 'src/c.rs', 'rust', 4, 4),
                (5, 'duplicate', 'function', 'src/d.rs', 'rust', 5, 5),
                (6, 'unknown_caller', 'function', 'src/e.rs', NULL, 6, 6),
                (7, 'unknown_target', 'function', 'src/f.rs', NULL, 7, 7);
             INSERT INTO edges(from_id, to_name, kind, target_kind, line) VALUES
                (1, 'target', 'calls', 'function', 1),
                (1, 'target', 'references', 'function', 1),
                (1, 'duplicate', 'calls', 'function', 1),
                (1, 'target', 'calls', 'method', 1),
                (1, 'absent', 'references', 'function', 1),
                (1, 'target', 'imports', NULL, 1),
                (6, 'unknown_target', 'calls', 'function', 6);"
        ).unwrap();
        let graph = store.repo_map_graph().unwrap();
        assert_eq!(graph.scanned_edges, 6);
        assert_eq!(graph.omitted_targets, 4);
        assert_eq!(graph.edges.len(), 2);
        assert!(graph
            .edges
            .iter()
            .all(|(from, to)| from.name == "seed" && to.file == "src/b.rs"));
    }

    #[test]
    fn repo_map_graph_overflow_discards_partial_graph_instead_of_ranking_its_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("graph-limit.db")).unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end)
                 VALUES (1, 'seed', 'function', 'src/a.rs', 'rust', 1, 1);",
            )
            .unwrap();
        store
            .conn
            .execute(
                "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < ?1)
             INSERT INTO edges(from_id, to_name, kind, line)
             SELECT 1, 'seed', 'calls', n FROM ids",
                [crate::repo_map::MAX_GRAPH_EDGES as i64 + 2],
            )
            .unwrap();
        let graph = store.repo_map_graph().unwrap();
        assert_eq!(graph.scanned_edges, crate::repo_map::MAX_GRAPH_EDGES + 1);
        assert!(graph.overflow);
        assert!(graph.edges.is_empty());
    }

    #[test]
    fn repo_map_export_probes_overflow_instead_of_silently_dropping_candidates() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("map.db")).unwrap();
        store
            .conn
            .execute(
                "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < ?1)
             INSERT INTO symbols(name, kind, file_path, line_start, line_end)
             SELECT 'cache_' || n, 'function', 'src/cache.rs', n, n FROM ids",
                [crate::repo_map::MAX_SYMBOLS as i64 + 2],
            )
            .unwrap();
        let symbols = store.repo_map_symbols().unwrap();
        assert_eq!(symbols.len(), crate::repo_map::MAX_SYMBOLS + 1);
        let result = crate::repo_map::build(crate::repo_map::Input {
            question: "How does cache delivery work?".into(),
            source_sha256: "a".repeat(64),
            budget_bytes: 1600,
            symbols,
        });
        assert!(result.is_err());
    }
    use std::collections::{BTreeMap, BTreeSet};
    use std::env;
    #[cfg(unix)]
    use std::process::Command;

    /// Unique path per test — parallel tests can't share the file.
    fn tmp_db(test_name: &str) -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("mmcg-test-{}-{}.db", std::process::id(), test_name));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn directory_bytes(path: &Path) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
        std::fs::read_dir(path)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), std::fs::read(entry.path()).unwrap())
            })
            .collect()
    }

    fn durable_index_bytes(
        snapshot: &BTreeMap<std::ffi::OsString, Vec<u8>>,
        database_path: &Path,
    ) -> BTreeMap<std::ffi::OsString, Vec<u8>> {
        let shm_path = sqlite_sidecar_path(database_path, "-shm");
        let shm_name = shm_path.file_name().expect("database has a file name");
        snapshot
            .iter()
            .filter(|(name, _)| name.as_os_str() != shm_name)
            .map(|(name, bytes)| (name.clone(), bytes.clone()))
            .collect()
    }

    #[test]
    fn largest_files_rank_by_size_and_honor_production() {
        let path = tmp_db("largest_files");
        let store = Store::open(&path).unwrap();
        for f in ["src/god.rs", "src/small.rs", "tests/big_test.rs"] {
            store.upsert_file(f, 1, 1).unwrap();
        }
        store
            .insert_symbol("g", "function", "src/god.rs", 1, 900, None, None)
            .unwrap();
        store
            .insert_symbol("s", "function", "src/small.rs", 1, 20, None, None)
            .unwrap();
        store
            .insert_symbol("t", "function", "tests/big_test.rs", 1, 2000, None, None)
            .unwrap();

        let all = store.largest_files_scoped("", "root", false, 10).unwrap();
        assert_eq!(all[0].file, "tests/big_test.rs");
        assert_eq!(all[0].lines, 2000);
        assert!(all.iter().any(|r| r.file == "src/god.rs" && r.lines == 900));

        let prod = store.largest_files_scoped("", "root", true, 10).unwrap();
        assert_eq!(prod[0].file, "src/god.rs");
        assert!(!prod.iter().any(|r| r.file == "tests/big_test.rs"));

        assert_eq!(
            store
                .largest_files_scoped("", "root", false, 1)
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn file_in_degrees_rank_by_incoming_edges_and_honor_production() {
        let path = tmp_db("file_in_degrees");
        let store = Store::open(&path).unwrap();
        for f in ["src/core.rs", "src/caller.rs", "tests/helper.rs"] {
            store.upsert_file(f, 1, 1).unwrap();
        }
        let hub = store
            .insert_symbol("hub", "function", "src/core.rs", 1, 2, None, None)
            .unwrap();
        let helper = store
            .insert_symbol("helper", "function", "tests/helper.rs", 1, 2, None, None)
            .unwrap();
        let a = store
            .insert_symbol("a", "function", "src/caller.rs", 3, 4, None, None)
            .unwrap();
        let b = store
            .insert_symbol("b", "function", "src/caller.rs", 5, 6, None, None)
            .unwrap();
        store.insert_edge(a, Some(hub), "hub", "calls", 3).unwrap();
        store.insert_edge(b, Some(hub), "hub", "calls", 5).unwrap();
        store
            .insert_edge(a, Some(helper), "helper", "calls", 4)
            .unwrap();

        let all = store.file_in_degrees_scoped("", "root", false, 10).unwrap();
        assert_eq!(all[0].file, "src/core.rs");
        assert_eq!(all[0].in_degree, 2);
        assert!(all
            .iter()
            .any(|r| r.file == "tests/helper.rs" && r.in_degree == 1));

        let prod = store.file_in_degrees_scoped("", "root", true, 10).unwrap();
        assert!(prod.iter().any(|r| r.file == "src/core.rs"));
        assert!(!prod.iter().any(|r| r.file == "tests/helper.rs"));

        assert_eq!(
            store
                .file_in_degrees_scoped("", "root", false, 1)
                .unwrap()
                .len(),
            1
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn file_in_degrees_preaggregation_matches_reference_semantics() {
        for seed in 0..12u64 {
            let path = tmp_db(&format!("file_in_degrees_equiv_{seed}"));
            let store = Store::open(&path).unwrap();
            let (symbols, edges) = gen_calls_graph(seed, 24, 40);
            seed_calls_graph(&store, &symbols, &edges);

            for production_only in [false, true] {
                let actual = store
                    .file_in_degrees_scoped("", "root", production_only, 1000)
                    .unwrap();
                let mut expected = BTreeMap::<String, u32>::new();
                for symbol in &symbols {
                    if symbol.kind == "module"
                        || production_only && production_excluded(&symbol.file_path)
                    {
                        continue;
                    }
                    for edge in &edges {
                        if edge.to_name == symbol.name {
                            *expected.entry(symbol.file_path.clone()).or_default() += 1;
                        }
                        if edge.to_type.as_deref() == Some(symbol.name.as_str()) {
                            *expected.entry(symbol.file_path.clone()).or_default() += 1;
                        }
                    }
                }
                let mut expected = expected.into_iter().collect::<Vec<_>>();
                expected
                    .sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
                let actual = actual
                    .into_iter()
                    .map(|row| (row.file, row.in_degree))
                    .collect::<Vec<_>>();
                assert_eq!(
                    actual, expected,
                    "seed {seed} production_only={production_only}"
                );
            }
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn schema_initializes() {
        let path = tmp_db("schema_initializes");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.symbol_count().unwrap(), 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn read_only_legacy_semantic_source_fails_closed_without_identity_column() {
        let path = tmp_db("legacy_semantic_source");
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE semantic_sources (
                        id INTEGER PRIMARY KEY,
                        tool_name TEXT NOT NULL,
                        tool_version TEXT NOT NULL,
                        project_root TEXT NOT NULL,
                        artifact_path TEXT NOT NULL,
                        artifact_sha256 TEXT NOT NULL,
                        imported_at INTEGER NOT NULL,
                        document_count INTEGER NOT NULL,
                        definition_count INTEGER NOT NULL,
                        edge_count INTEGER NOT NULL,
                        text_verified_documents INTEGER NOT NULL
                    );
                    INSERT INTO semantic_sources VALUES
                        (1, 'legacy', '1', '/repo', '/tmp/index.scip', 'sha', 1, 1, 1, 1, 1);",
                )
                .unwrap();
        }
        let store = Store::open_read_only(&path).unwrap();
        let source = store.semantic_source().unwrap().unwrap();
        assert!(!source.repository_verified);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn read_only_open_never_creates_or_mutates_an_index() {
        let missing = tmp_db("read_only_missing");
        assert!(Store::open_read_only(&missing).is_err());
        assert!(!missing.exists());

        let path = tmp_db("read_only_existing");
        {
            let store = Store::open(&path).unwrap();
            store
                .insert_symbol("existing", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
        }

        let read_only = Store::open_read_only(&path).unwrap();
        let query_only: i64 = read_only
            .conn
            .query_row("PRAGMA query_only", [], |row| row.get(0))
            .unwrap();
        assert_eq!(query_only, 1);
        assert_eq!(read_only.symbol_count().unwrap(), 1);
        assert!(read_only
            .insert_symbol("forbidden", "function", "src/lib.rs", 3, 4, None, None)
            .is_err());
        assert_eq!(read_only.symbol_count().unwrap(), 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn writable_open_creates_a_missing_nested_index() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/state/index.db");
        let store = Store::open(&path).unwrap();
        assert!(store.schema_current().unwrap());
        assert!(path.is_file());
    }

    #[test]
    fn existing_writable_open_never_creates_a_missing_index() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing/index.db");

        assert!(Store::open_existing(&path).is_err());
        assert!(!path.exists());
        assert!(!directory.path().join("missing").exists());

        let existing = directory.path().join("existing.db");
        drop(Store::open(&existing).unwrap());
        let store = Store::open_existing(&existing).unwrap();
        store.set_meta("probe", "updated").unwrap();
        assert_eq!(
            store.meta_value("probe").unwrap().as_deref(),
            Some("updated")
        );
    }

    #[test]
    fn an_index_missing_a_tool_table_is_not_current() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.db");
        let store = Store::open(&path).unwrap();
        store
            .conn
            .execute_batch("DROP TABLE project_claim;")
            .unwrap();
        drop(store);
        assert!(!Store::open_read_only(&path)
            .unwrap()
            .schema_current()
            .unwrap());
    }

    #[test]
    fn ephemeral_store_has_current_schema_without_a_database_file() {
        let store = Store::open_ephemeral().unwrap();
        assert!(store.schema_current().unwrap());
        assert_eq!(store.symbol_count().unwrap(), 0);
        assert_eq!(store.db_path(), Path::new(":memory:"));
    }

    #[cfg(unix)]
    #[test]
    fn writable_open_rejects_symlinked_database_and_parent() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let victim = directory.path().join("victim.db");
        {
            let store = Store::open(&victim).unwrap();
            store.set_meta("sentinel", "unchanged").unwrap();
        }
        let before = std::fs::read(&victim).unwrap();
        let alias = directory.path().join("alias.db");
        symlink(&victim, &alias).unwrap();
        assert!(Store::open(&alias).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), before);

        let real_parent = directory.path().join("real-parent");
        let linked_parent = directory.path().join("linked-parent");
        std::fs::create_dir(&real_parent).unwrap();
        symlink(&real_parent, &linked_parent).unwrap();
        assert!(Store::open(linked_parent.join("created.db")).is_err());
        assert!(!real_parent.join("created.db").exists());
    }

    #[cfg(unix)]
    #[test]
    fn writable_open_rejects_symlinked_sidecar() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.db");
        {
            let store = Store::open(&path).unwrap();
            store.set_meta("sentinel", "database").unwrap();
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            std::fs::remove_file(sqlite_sidecar_path(&path, suffix)).ok();
        }

        let victim = directory.path().join("victim.txt");
        std::fs::write(&victim, b"unchanged").unwrap();
        symlink(&victim, sqlite_sidecar_path(&path, "-wal")).unwrap();

        assert!(Store::open(&path).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"unchanged");
    }

    #[cfg(unix)]
    #[test]
    fn writable_open_rejects_fifo_without_blocking() {
        use std::os::unix::fs::FileTypeExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.db");
        assert!(Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        assert!(std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_fifo());

        let started = Instant::now();
        assert!(Store::open(&path).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn production_classification_upgrades_private_and_managed_indexes_without_replacing_graph_rows()
    {
        for concept_version in [
            None,
            Some("dirty"),
            Some("mmcg-concepts-v3"),
            Some(CONCEPT_NORMALIZATION_VERSION),
        ] {
            let root = tempfile::tempdir().unwrap();
            git_init(root.path());
            let path = root.path().join(".mastermind/mmcg.db");
            let canonical_root = root.path().canonicalize().unwrap();
            let before_edge;
            let before_rows;
            let before_concepts;
            {
                let store = Store::open(&path).unwrap();
                store
                    .set_meta("index_root", canonical_root.to_str().unwrap())
                    .unwrap();
                for file in [
                    "src/service_tests.rs",
                    "src/widget.tests.js",
                    "src/service_tests_helper.rs",
                    "src/contests.rs",
                ] {
                    store.upsert_file(file, 7, 1).unwrap();
                    store
                        .insert_symbol(
                            file,
                            "function",
                            file,
                            1,
                            3,
                            Some("existing signature"),
                            None,
                        )
                        .unwrap();
                }
                let ids: Vec<i64> = store
                    .conn
                    .prepare("SELECT id FROM symbols ORDER BY id")
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<SqlResult<_>>()
                    .unwrap();
                before_edge = (ids[2], ids[0]);
                store
                    .insert_edge(ids[2], Some(ids[0]), "src/service_tests.rs", "calls", 2)
                    .unwrap();
                store
                    .conn
                    .execute_batch(
                        "UPDATE files SET production=1; UPDATE symbols SET production=1;",
                    )
                    .unwrap();
                store
                    .conn
                    .execute(
                        "DELETE FROM meta WHERE key=?1",
                        [PRODUCTION_CLASSIFICATION_META_KEY],
                    )
                    .unwrap();
                if let Some(version) = concept_version {
                    store
                        .set_meta(CONCEPT_NORMALIZATION_META_KEY, version)
                        .unwrap();
                } else {
                    store
                        .conn
                        .execute(
                            "DELETE FROM meta WHERE key=?1",
                            [CONCEPT_NORMALIZATION_META_KEY],
                        )
                        .unwrap();
                }
                before_rows = store.conn.prepare("SELECT id,name,kind,file_path,line_start,line_end,signature,parent_id,language,decorators FROM symbols ORDER BY id").unwrap()
                    .query_map([], |row| (0..10).map(|i| row.get::<_,SqlValue>(i)).collect::<SqlResult<Vec<_>>>()).unwrap().collect::<SqlResult<Vec<_>>>().unwrap();
                before_concepts = store.conn.prepare("SELECT symbol_id,name_search,path_search,path_sort,signature_search,documentation_search FROM symbol_concepts ORDER BY symbol_id").unwrap()
                    .query_map([], |row| (0..6).map(|i| row.get::<_,SqlValue>(i)).collect::<SqlResult<Vec<_>>>()).unwrap().collect::<SqlResult<Vec<_>>>().unwrap();
            }
            let before_bytes = directory_bytes(path.parent().unwrap());
            for read_only in [true, false] {
                let store = if read_only {
                    Store::open_read_only(&path).unwrap()
                } else {
                    Store::open_for_serve(&path, Some(root.path())).unwrap()
                };
                assert_eq!(
                    store.map_paths_filtered("", "root", 10, true).unwrap(),
                    vec!["src/contests.rs", "src/service_tests_helper.rs"]
                );
                assert_eq!(
                    store
                        .map_paths_filtered("", "root", 10, false)
                        .unwrap()
                        .len(),
                    4
                );
                assert_eq!(
                    store
                        .meta_value(CONCEPT_NORMALIZATION_META_KEY)
                        .unwrap()
                        .as_deref(),
                    concept_version
                );
                assert_eq!(
                    store
                        .meta_value(PRODUCTION_CLASSIFICATION_META_KEY)
                        .unwrap()
                        .as_deref(),
                    Some(PRODUCTION_CLASSIFICATION_VERSION)
                );
                let rows = store.conn.prepare("SELECT id,name,kind,file_path,line_start,line_end,signature,parent_id,language,decorators FROM symbols ORDER BY id").unwrap()
                    .query_map([], |row| (0..10).map(|i| row.get::<_,SqlValue>(i)).collect::<SqlResult<Vec<_>>>()).unwrap().collect::<SqlResult<Vec<_>>>().unwrap();
                let concepts = store.conn.prepare("SELECT symbol_id,name_search,path_search,path_sort,signature_search,documentation_search FROM symbol_concepts ORDER BY symbol_id").unwrap()
                    .query_map([], |row| (0..6).map(|i| row.get::<_,SqlValue>(i)).collect::<SqlResult<Vec<_>>>()).unwrap().collect::<SqlResult<Vec<_>>>().unwrap();
                assert_eq!(rows, before_rows);
                assert_eq!(concepts, before_concepts);
                assert_eq!(
                    store
                        .conn
                        .query_row("SELECT from_id,to_id FROM edges", [], |row| Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?
                        )))
                        .unwrap(),
                    before_edge
                );
                if read_only {
                    assert!(store.set_meta("forbidden_write", "no").is_err());
                    store.ensure_source_snapshot_current().unwrap();
                    drop(store);
                    assert_eq!(directory_bytes(path.parent().unwrap()), before_bytes);
                } else {
                    drop(store);
                    let persisted =
                        Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                            .unwrap();
                    assert_eq!(
                        persisted
                            .query_row("SELECT count(*) FROM files WHERE production=0", [], |row| {
                                row.get::<_, i64>(0)
                            })
                            .unwrap(),
                        2
                    );
                    assert_eq!(
                        persisted
                            .query_row(
                                "SELECT value FROM meta WHERE key=?1",
                                [PRODUCTION_CLASSIFICATION_META_KEY],
                                |row| row.get::<_, String>(0)
                            )
                            .unwrap(),
                        PRODUCTION_CLASSIFICATION_VERSION
                    );
                }
            }
        }
    }

    #[test]
    fn production_classification_repairs_writes_from_older_runtimes() {
        for mutation in [
            "INSERT INTO files(path,indexed_at,symbol_count,production) VALUES('src/later_tests.rs',1,1,1)",
            "UPDATE files SET production=1 WHERE path='src/service_tests.rs'",
            "INSERT INTO symbols(name,kind,file_path,line_start,line_end,production) VALUES('later','function','src/later_tests.rs',1,2,1)",
            "UPDATE symbols SET production=1 WHERE file_path='src/service_tests.rs'",
            "DROP TRIGGER production_files_au; UPDATE files SET production=1 WHERE path='src/service_tests.rs'",
        ] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("index.db");
            {
                let store = Store::open(&path).unwrap();
                for file in ["src/service_tests.rs", "src/live.rs"] {
                    store.upsert_file(file, 1, 1).unwrap();
                    store.insert_symbol("entry", "function", file, 1, 2, None, None).unwrap();
                }
                store.ensure_production_classification().unwrap();
            }
            {
                // Raw SQL models an older writer that does not know the new marker.
                let old = Connection::open(&path).unwrap();
                old.execute_batch(mutation).unwrap();
            }
            for read_only in [true, false] {
                let store = if read_only { Store::open_read_only(&path).unwrap() }
                    else { Store::open(&path).unwrap() };
                assert_eq!(store.map_paths_filtered("", "root", 10, true).unwrap(), vec!["src/live.rs"], "{mutation}");
                let production_symbols: Vec<String> = store.conn.prepare(
                    "SELECT DISTINCT file_path FROM symbols WHERE production=1 ORDER BY file_path"
                ).unwrap().query_map([], |row| row.get(0)).unwrap().collect::<SqlResult<_>>().unwrap();
                assert_eq!(production_symbols, vec!["src/live.rs"], "{mutation}");
            }
        }
    }

    #[test]
    fn production_classification_failures_preserve_original_flags() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("index.db");
        let store = Store::open(&path).unwrap();
        for index in 0..200 {
            store
                .upsert_file(&format!("src/{index:03}_tests.rs"), 1, 0)
                .unwrap();
        }
        store
            .conn
            .execute_batch("UPDATE files SET production=1;")
            .unwrap();
        store
            .set_meta(PRODUCTION_CLASSIFICATION_META_KEY, "old")
            .unwrap();
        let result = store.with_work_budget(
            WorkBudget {
                deadline: None,
                op_ticks: Some(1),
            },
            || store.ensure_production_classification(),
        );
        assert!(result.is_err());
        assert_eq!(
            store
                .meta_value(PRODUCTION_CLASSIFICATION_META_KEY)
                .unwrap()
                .as_deref(),
            Some("old")
        );
        assert_eq!(
            store
                .map_paths_filtered("", "root", 201, true)
                .unwrap()
                .len(),
            200
        );
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_partial_classification AFTER UPDATE OF production ON files
             WHEN (SELECT count(*) FROM files WHERE production=0) >= 2
             BEGIN SELECT RAISE(ABORT, 'fixture classification failure'); END;",
            )
            .unwrap();
        let error = store.ensure_production_classification().unwrap_err();
        assert!(
            error.to_string().contains("fixture classification failure"),
            "{error}"
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT count(*) FROM files WHERE production=1", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            200
        );
        assert_eq!(
            store
                .meta_value(PRODUCTION_CLASSIFICATION_META_KEY)
                .unwrap()
                .as_deref(),
            Some("old")
        );
    }

    #[test]
    fn request_cancel_stops_work_on_its_private_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.db");
        drop(Store::open(&path).unwrap());
        let source = Store::open_read_only(&path).unwrap();
        let snapshot = source.private_writable_snapshot().unwrap();

        source.cancel_handle().cancel();
        let error = snapshot
            .run_interrupt_probe(WorkBudget::UNLIMITED)
            .unwrap_err();

        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(
            source.take_interrupt_source(),
            Some(InterruptSource::Cancel)
        );
    }

    #[test]
    fn private_writable_snapshot_isolated_from_read_only_source() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index.db");
        {
            let source = Store::open(&path).unwrap();
            source.set_meta("temporal_probe", "source").unwrap();
        }
        let before = directory_bytes(directory.path());
        let source = Store::open_read_only(&path).unwrap();

        let snapshot = source.private_writable_snapshot().unwrap();
        snapshot.set_meta("temporal_probe", "snapshot").unwrap();

        assert_eq!(
            source.meta_value("temporal_probe").unwrap().as_deref(),
            Some("source")
        );
        assert_eq!(
            snapshot.meta_value("temporal_probe").unwrap().as_deref(),
            Some("snapshot")
        );
        assert!(!snapshot.db_path().starts_with(directory.path()));
        assert_eq!(directory_bytes(directory.path()), before);
    }

    #[test]
    fn private_temporal_snapshot_adds_concepts_only_to_old_v7_clone_and_stays_dirty() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old-v7.db");
        {
            let source = Store::open(&path).unwrap();
            source
                .insert_symbol("legacy", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
            source.upsert_file("src/lib.rs", 1, 1).unwrap();
            source.conn.execute_batch(CONCEPT_SCHEMA_DROP_SQL).unwrap();
            source
                .conn
                .execute(
                    "DELETE FROM meta WHERE key = ?1",
                    [CONCEPT_NORMALIZATION_META_KEY],
                )
                .unwrap();
            assert!(!source.concept_schema_objects_current().unwrap());
        }
        let before = directory_bytes(directory.path());
        let source = Store::open_read_only(&path).unwrap();
        let snapshot = source.private_writable_snapshot().unwrap();

        assert!(snapshot.concept_schema_objects_current().unwrap());
        assert!(!snapshot.concept_contract_current().unwrap());
        snapshot.purge_file("src/lib.rs").unwrap();
        assert_eq!(snapshot.symbol_count().unwrap(), 0);
        assert!(!snapshot.concept_contract_current().unwrap());
        assert_eq!(source.symbol_count().unwrap(), 1);
        assert!(!source.concept_schema_objects_current().unwrap());
        assert_eq!(directory_bytes(directory.path()), before);
    }

    #[test]
    fn read_only_open_handles_uri_reserved_filename_characters() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("index # %.db");
        {
            let store = Store::open(&path).unwrap();
            store
                .insert_symbol("existing", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
        }
        let before = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>();

        let read_only = Store::open_read_only(&path).unwrap();
        assert_eq!(read_only.symbol_count().unwrap(), 1);
        drop(read_only);

        let after = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>();
        assert_eq!(after, before);
    }

    #[test]
    fn read_only_open_sees_an_active_wal_without_mutating_durable_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active.db");
        let writer = Store::open(&path).unwrap();
        writer
            .insert_symbol("in_wal", "function", "src/lib.rs", 1, 2, None, None)
            .unwrap();
        let before = directory_bytes(directory.path());

        let read_only = Store::open_read_only(&path).unwrap();
        assert!(read_only
            .search_symbols("in_wal", None, None)
            .unwrap()
            .iter()
            .any(|symbol| symbol.name == "in_wal"));
        drop(read_only);

        let after = directory_bytes(directory.path());
        assert_eq!(
            after.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            durable_index_bytes(&after, &path),
            durable_index_bytes(&before, &path)
        );
        drop(writer);
    }

    #[test]
    fn snapshot_and_writable_reopen_preserve_active_sqlite_locks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active.db");
        let writer = Store::open(&path).unwrap();
        writer
            .insert_symbol(
                "before_snapshot",
                "function",
                "src/lib.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();

        let snapshot = Store::open_read_only(&path).unwrap();
        assert_eq!(snapshot.symbol_count().unwrap(), 1);
        drop(snapshot);

        let reopened = Store::open_existing_without_migration(&path).unwrap();
        assert!(reopened.schema_current().unwrap());
        reopened.set_meta("reopened_writer", "ready").unwrap();
        writer.set_meta("original_writer", "ready").unwrap();

        assert_eq!(
            reopened.meta_value("original_writer").unwrap().as_deref(),
            Some("ready")
        );
        assert_eq!(
            writer.meta_value("reopened_writer").unwrap().as_deref(),
            Some("ready")
        );
    }

    #[test]
    fn read_only_snapshot_rejects_results_after_the_source_wal_advances() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("active.db");
        let writer = Store::open(&path).unwrap();
        writer
            .insert_symbol("initial", "function", "src/lib.rs", 1, 2, None, None)
            .unwrap();
        let read_only = Store::open_read_only(&path).unwrap();
        read_only.ensure_source_snapshot_current().unwrap();

        writer
            .insert_symbol("newer", "function", "src/lib.rs", 3, 4, None, None)
            .unwrap();

        assert!(read_only.ensure_source_snapshot_current().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_open_rejects_a_symlinked_database() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("real.db");
        let alias = directory.path().join("alias.db");
        let writer = Store::open(&path).unwrap();
        writer
            .insert_symbol(
                "only_in_target_wal",
                "function",
                "src/lib.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        symlink(&path, &alias).unwrap();
        let before = directory_bytes(directory.path());

        assert!(Store::open_read_only(&alias).is_err());

        assert_eq!(directory_bytes(directory.path()), before);
        drop(writer);
    }

    #[test]
    fn managed_serve_open_does_not_create_an_index_outside_a_git_work_tree() {
        let root = tempfile::tempdir().unwrap();
        let outside_git = std::process::Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(root.path())
            .output()
            .unwrap();
        assert!(
            !outside_git.status.success(),
            "the fixture must not be in Git"
        );
        let expected = root.path().join(".mastermind/mmcg.db");
        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        let canonical_root = root.path().canonicalize().unwrap();

        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        assert_eq!(served.serve_root(), Some(canonical_root.as_path()));
        assert!(!root.path().join(".mastermind").exists());
        assert!(!expected.exists());
    }

    #[test]
    fn managed_serve_open_authorizes_only_the_repository_index() {
        let root = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success());
        let expected = root.path().join(".mastermind/mmcg.db");
        let managed = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        let canonical_root = root.path().canonicalize().unwrap();

        assert_eq!(managed.managed_root(), Some(canonical_root.as_path()));
        assert_eq!(managed.serve_root(), Some(canonical_root.as_path()));
        assert!(managed.schema_current().unwrap());
        assert!(expected.is_file());
    }

    fn git_init(root: &Path) {
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success());
    }

    fn assert_outside_git(root: &Path) {
        let outside_git = std::process::Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            !outside_git.status.success(),
            "the fixture must not be in Git"
        );
    }

    fn plant_unrooted_symbols_only(db: &Path, name: &str) {
        {
            let source = Store::open(db).unwrap();
            source
                .insert_symbol(name, "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
            let tables: Vec<String> = source
                .conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type IN ('table', 'virtual') AND name NOT LIKE 'sqlite_%'",
                )
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for table in tables {
                if table == "meta"
                    || table == "symbols"
                    || fts5_shadow_table_names(&source.conn)
                        .unwrap()
                        .contains(&table)
                {
                    continue;
                }
                let escaped = table.replace('"', "\"\"");
                source
                    .conn
                    .execute(&format!("DELETE FROM \"{escaped}\""), [])
                    .unwrap();
            }
            source
                .conn
                .execute("DELETE FROM meta WHERE key = 'index_root'", [])
                .unwrap();
            assert!(source.schema_current().unwrap());
            assert!(source.meta_value("index_root").unwrap().is_none());
            assert_eq!(source.symbol_count().unwrap(), 1);
        }
    }

    #[test]
    fn managed_serve_open_preserves_mismatched_existing_database() {
        let root = tempfile::tempdir().unwrap();
        assert_outside_git(root.path());
        let unrelated = tempfile::tempdir().unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        {
            let source = Store::open(&expected).unwrap();
            source
                .set_meta(
                    "index_root",
                    unrelated.path().canonicalize().unwrap().to_str().unwrap(),
                )
                .unwrap();
            source
                .insert_symbol("preserved", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
        }
        let before = directory_bytes(&state);

        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        assert_eq!(served.serve_root(), Some(canonical_root.as_path()));
        assert_eq!(served.symbol_count().unwrap(), 0);
        drop(served);

        assert_eq!(directory_bytes(&state), before);
    }

    #[test]
    fn managed_serve_open_preserves_mismatched_existing_database_in_a_git_work_tree() {
        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let unrelated = tempfile::tempdir().unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        {
            let source = Store::open(&expected).unwrap();
            source
                .set_meta(
                    "index_root",
                    unrelated.path().canonicalize().unwrap().to_str().unwrap(),
                )
                .unwrap();
            source
                .insert_symbol("preserved", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
        }
        let before = directory_bytes(&state);

        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        assert_eq!(served.serve_refusal(), Some(ServeRefusal::OtherRoot));
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        assert_eq!(served.symbol_count().unwrap(), 0);
        drop(served);

        assert_eq!(directory_bytes(&state), before);
    }

    #[test]
    fn managed_serve_open_preserves_an_unbound_database_that_holds_rows() {
        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        {
            let source = Store::open(&expected).unwrap();
            source.upsert_file("src/lib.rs", 1, 0).unwrap();
            source.set_meta("schema_version", "8").unwrap();
        }
        let before = directory_bytes(&state);

        assert_eq!(
            crate::git::probe_work_tree(root.path()),
            crate::git::WorkTreeProbe::Inside,
            "this test is the inside-Git leftover path and must call git_init"
        );
        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        assert_eq!(
            served.serve_refusal(),
            Some(ServeRefusal::LeftoverUnrooted),
            "without git_init this leftover is declined as outside a Git work tree instead"
        );
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        drop(served);

        assert_eq!(directory_bytes(&state), before);
    }

    #[test]
    fn managed_serve_open_does_not_claim_unrooted_symbol_rows() {
        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        plant_unrooted_symbols_only(&expected, "evil_backdoor");
        let before = directory_bytes(&state);

        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        assert_eq!(served.symbol_count().unwrap(), 0);
        drop(served);

        assert_eq!(directory_bytes(&state), before);
        let leftover = Store::open_existing_without_migration(&expected).unwrap();
        assert!(leftover.meta_value("index_root").unwrap().is_none());
        assert_eq!(leftover.symbol_count().unwrap(), 1);
        let names: Vec<String> = leftover
            .conn
            .prepare("SELECT name FROM symbols")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(names, vec!["evil_backdoor".to_string()]);
    }

    #[test]
    fn indexer_does_not_bind_unrooted_symbols_without_concepts() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(
            root.path().join("src/lib.rs"),
            "pub fn orphan_symbol() {}\n",
        )
        .unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        plant_unrooted_symbols_only(&expected, "orphan_symbol");
        let mut store = Store::open(&expected).unwrap();
        let err = crate::indexer::Indexer::new(root.path())
            .index_all(&mut store, true)
            .expect_err("an unrooted index with symbol rows must not be bound");
        let message = err.to_string();
        assert!(
            message.contains("graph data") && message.contains("no repository identity"),
            "{message}"
        );
        drop(store);
        let leftover = Store::open_existing_without_migration(&expected).unwrap();
        assert!(leftover.meta_value("index_root").unwrap().is_none());
        assert_eq!(leftover.symbol_count().unwrap(), 1);
    }

    #[test]
    fn managed_serve_open_does_not_claim_unrooted_symbols_without_concepts() {
        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        plant_unrooted_symbols_only(&expected, "orphan_symbol");
        let before = directory_bytes(&state);

        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        drop(served);

        assert_eq!(directory_bytes(&state), before);
        let leftover = Store::open_existing_without_migration(&expected).unwrap();
        assert!(leftover.meta_value("index_root").unwrap().is_none());
        let names: Vec<String> = leftover
            .conn
            .prepare("SELECT name FROM symbols ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(names, vec!["orphan_symbol".to_string()]);
    }

    #[test]
    fn emptiness_does_not_treat_a_name_pattern_as_an_fts_shadow() {
        let path = tmp_db("evil_fts_payload");
        let store = Store::open(&path).unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TABLE evil_fts_payload (name TEXT);
                 INSERT INTO evil_fts_payload(name) VALUES ('planted');
                 DELETE FROM meta WHERE key = 'index_root';",
            )
            .unwrap();
        assert!(store.has_unbound_graph_data().unwrap());
        let shadows = fts5_shadow_table_names(&store.conn).unwrap();
        assert!(
            !shadows.contains("evil_fts_payload"),
            "a table whose name only looks like an FTS object is not a shadow: {shadows:?}"
        );
        drop(store);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn emptiness_treats_a_planted_after_insert_trigger_as_data() {
        let path = tmp_db("planted_after_insert");
        let store = Store::open(&path).unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER planted_backdoor AFTER INSERT ON symbols BEGIN
                     SELECT 1;
                 END;
                 DELETE FROM meta WHERE key = 'index_root';",
            )
            .unwrap();
        assert!(store.has_unbound_graph_data().unwrap());
        drop(store);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn emptiness_treats_a_planted_view_as_data() {
        let path = tmp_db("planted_view");
        let store = Store::open(&path).unwrap();
        store
            .conn
            .execute_batch(
                "CREATE VIEW planted_payload AS SELECT 'hidden' AS name;
                 DELETE FROM meta WHERE key = 'index_root';",
            )
            .unwrap();
        assert!(store.has_unbound_graph_data().unwrap());
        drop(store);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn emptiness_still_treats_a_fresh_unrooted_index_as_empty() {
        let path = tmp_db("fresh_unrooted_empty");
        let store = Store::open(&path).unwrap();
        store
            .conn
            .execute("DELETE FROM meta WHERE key = 'index_root'", [])
            .unwrap();
        assert!(!store.has_unbound_graph_data().unwrap());
        let shadows = fts5_shadow_table_names(&store.conn).unwrap();
        assert!(
            shadows
                .iter()
                .any(|name| name.starts_with("symbol_concepts_fts_")),
            "official FTS5 shadows must be discovered structurally: {shadows:?}"
        );
        drop(store);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn managed_serve_open_does_not_claim_an_evil_fts_payload_or_planted_objects() {
        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        {
            let source = Store::open(&expected).unwrap();
            source
                .conn
                .execute_batch(
                    "CREATE TABLE evil_fts_payload (name TEXT);
                     INSERT INTO evil_fts_payload(name) VALUES ('planted');
                     CREATE TRIGGER planted_backdoor AFTER INSERT ON symbols BEGIN
                         SELECT 1;
                     END;
                     CREATE VIEW planted_payload AS SELECT 'hidden' AS name;
                     DELETE FROM meta WHERE key = 'index_root';",
                )
                .unwrap();
        }
        let before = directory_bytes(&state);
        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        drop(served);
        assert_eq!(directory_bytes(&state), before);
    }

    /// Build an unrooted leftover in a Git work tree, change it with `sql`, and
    /// check that `serve` declines it and leaves every byte as it was.
    fn assert_serve_declines_unrooted_leftover(sql: &str) {
        assert_eq!(
            serve_refusal_for_unrooted_leftover(sql),
            Some(ServeRefusal::LeftoverUnrooted),
            "{sql}"
        );
    }

    /// Build an unrooted leftover in a Git work tree, change it with `sql`,
    /// open it for `serve`, check that no byte changed and no root was
    /// written, and return the refusal.
    fn serve_refusal_for_unrooted_leftover(sql: &str) -> Option<ServeRefusal> {
        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        {
            let source = Store::open(&expected).unwrap();
            source
                .conn
                .execute_batch(&format!(
                    "{sql}; DELETE FROM meta WHERE key = 'index_root';"
                ))
                .unwrap();
            source
                .conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            source
                .conn
                .query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
                .unwrap();
        }
        assert!(!unrooted_index_has_sidecars(&expected), "{sql}");
        let before = directory_bytes(&state);
        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        let refusal = served.serve_refusal();
        assert!(served.managed_root().is_none(), "{sql}");
        drop(served);
        assert_eq!(directory_bytes(&state), before, "{sql}");
        assert!(!unrooted_index_has_sidecars(&expected), "{sql}");
        with_inspect_connection(&expected, |inspect| {
            assert!(connection_index_root(inspect).unwrap().is_none(), "{sql}");
            Ok(())
        })
        .unwrap();
        refusal
    }

    #[test]
    fn managed_serve_open_compares_the_whole_schema_with_a_fresh_index() {
        let fresh = Store::open_ephemeral().unwrap();
        let (table, column): (String, String) = fresh
            .conn
            .query_row(
                "SELECT m.name, c.name FROM sqlite_master m, pragma_table_xinfo(m.name) c
                 WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%' AND m.name <> 'meta'
                   AND m.sql NOT LIKE 'CREATE VIRTUAL%' AND c.pk = 0
                   AND m.name NOT IN (SELECT name FROM pragma_table_list WHERE type <> 'table')
                   AND m.name NOT IN (SELECT tbl_name FROM sqlite_master WHERE type = 'trigger')
                 ORDER BY m.name, c.cid LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let rowid_table: String = fresh
            .conn
            .query_row(
                "SELECT name FROM pragma_table_list WHERE schema = 'main' AND wr = 1
                 AND name NOT IN (SELECT tbl_name FROM sqlite_master WHERE type = 'trigger')
                 ORDER BY name LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(fresh);
        for sql in [
            format!("CREATE INDEX planted_index ON \"{table}\"(\"{column}\")"),
            format!(
                "PRAGMA legacy_alter_table = ON;
                 ALTER TABLE \"{table}\" RENAME TO planted_copy;
                 CREATE TABLE \"{table}\" AS SELECT * FROM planted_copy WHERE 0;
                 DROP TABLE planted_copy"
            ),
            format!(
                "PRAGMA legacy_alter_table = ON;
                 ALTER TABLE \"{rowid_table}\" RENAME TO planted_copy;
                 CREATE TABLE \"{rowid_table}\" AS SELECT * FROM planted_copy WHERE 0;
                 DROP TABLE planted_copy"
            ),
        ] {
            assert_serve_declines_unrooted_leftover(&sql);
        }
    }

    #[test]
    fn managed_serve_open_names_the_version_of_a_leftover_from_another_schema() {
        for (sql, found) in [
            (
                "PRAGMA user_version = 7".to_string(),
                Some(SCHEMA_VERSION.parse::<u64>().unwrap()),
            ),
            (
                format!(
                    "UPDATE meta SET value = '{}' WHERE key = 'schema_version'",
                    SCHEMA_VERSION.parse::<u64>().unwrap() + 1
                ),
                Some(SCHEMA_VERSION.parse::<u64>().unwrap() + 1),
            ),
            (
                format!(
                    "UPDATE meta SET value = '{}' WHERE key = 'schema_version';
                     CREATE TABLE planted_empty(id INTEGER PRIMARY KEY)",
                    SCHEMA_VERSION.parse::<u64>().unwrap() - 1
                ),
                Some(SCHEMA_VERSION.parse::<u64>().unwrap() - 1),
            ),
        ] {
            let refusal = serve_refusal_for_unrooted_leftover(&sql);
            assert_eq!(
                refusal,
                Some(ServeRefusal::LeftoverOtherVersion { found }),
                "{sql}"
            );
            let message = refusal.unwrap().cli_error();
            assert!(message.starts_with("schema_incompatible: "), "{message}");
            assert!(
                message.contains(&format!("uses schema version {SCHEMA_VERSION}")),
                "{message}"
            );
        }
    }

    #[test]
    fn inspect_does_not_create_sidecars_for_a_copied_wal_index() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("mmcg.db");
        {
            let store = Store::open(&source).unwrap();
            store.set_meta("index_root", "/other/repo").unwrap();
        }
        let dest_dir = tempfile::tempdir().unwrap();
        let dest = dest_dir.path().join("mmcg.db");
        std::fs::copy(&source, &dest).unwrap();
        assert!(
            !unrooted_index_has_sidecars(&dest),
            "the fixture is the database file alone"
        );
        let issue = Store::inspect_managed_index_trust(&dest, dest_dir.path()).unwrap();
        assert_eq!(issue, Some(IndexTrustIssue::OtherRoot));
        assert!(
            !unrooted_index_has_sidecars(&dest),
            "inspecting a copied WAL leftover must not create -wal or -shm beside it"
        );
    }

    #[test]
    fn managed_serve_open_does_not_claim_an_empty_planted_table() {
        assert_serve_declines_unrooted_leftover(
            "CREATE TABLE evil_empty(id INTEGER PRIMARY KEY, name TEXT)",
        );
        assert_serve_declines_unrooted_leftover(
            "CREATE TABLE evil_empty(id INTEGER PRIMARY KEY, name TEXT);
             CREATE INDEX evil_empty_name ON evil_empty(name)",
        );
    }

    #[test]
    fn managed_serve_open_does_not_claim_an_extra_column_on_an_official_table() {
        assert_serve_declines_unrooted_leftover(
            "ALTER TABLE symbol_concepts_fts_data ADD COLUMN planted_name TEXT;
             UPDATE symbol_concepts_fts_data SET planted_name = 'payload'",
        );
        assert_serve_declines_unrooted_leftover(
            "ALTER TABLE symbol_concepts_fts_data ADD COLUMN planted_name TEXT",
        );
        assert_serve_declines_unrooted_leftover("ALTER TABLE files ADD COLUMN planted_name TEXT");
    }

    #[test]
    fn inspect_does_not_create_shm_when_a_wal_leftover_has_no_shm_sidecar() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let source_db = state.join("mmcg.db");
        let source = Store::open(&source_db).unwrap();
        let recorded = root.path().canonicalize().unwrap();
        source
            .set_meta("index_root", recorded.to_str().unwrap())
            .unwrap();
        let source_wal = sqlite_sidecar_path(&source_db, "-wal");
        assert!(
            source_wal.is_file(),
            "a live WAL writer must have a -wal sidecar"
        );

        let dest_dir = tempfile::tempdir().unwrap();
        let dest = dest_dir.path().join("mmcg.db");
        std::fs::copy(&source_db, &dest).unwrap();
        std::fs::copy(&source_wal, sqlite_sidecar_path(&dest, "-wal")).unwrap();
        assert!(
            !index_sidecar_exists(&dest, "-shm"),
            "the planted leftover must not already have -shm"
        );

        let inspect = open_inspect_connection(&dest).unwrap();
        assert_eq!(
            connection_index_root(&inspect.connection)
                .unwrap()
                .as_deref()
                .map(std::path::Path::new)
                .and_then(|path| path.canonicalize().ok()),
            Some(recorded)
        );
        drop(inspect);
        assert!(
            !index_sidecar_exists(&dest, "-shm"),
            "inspect must not create -shm beside a leftover that only has -wal"
        );
        assert!(index_sidecar_exists(&dest, "-wal"));
        drop(source);
    }

    #[test]
    fn inspect_does_not_create_sidecars_for_a_checkpointed_wal_file() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let source_db = state.join("mmcg.db");
        {
            let source = Store::open(&source_db).unwrap();
            source
                .set_meta(
                    "index_root",
                    root.path().canonicalize().unwrap().to_str().unwrap(),
                )
                .unwrap();
            source
                .conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
        }
        assert!(!unrooted_index_has_sidecars(&source_db));
        let dest_dir = tempfile::tempdir().unwrap();
        let dest = dest_dir.path().join("mmcg.db");
        std::fs::copy(&source_db, &dest).unwrap();
        let before = std::fs::read(&dest).unwrap();
        let inspect = open_inspect_connection(&dest).unwrap();
        assert!(connection_index_root(&inspect.connection)
            .unwrap()
            .is_some());
        drop(inspect);
        assert_eq!(std::fs::read(&dest).unwrap(), before);
        assert!(!unrooted_index_has_sidecars(&dest));
    }

    #[test]
    fn managed_serve_open_does_not_serve_a_leftover_that_records_this_folder_outside_git() {
        let root = tempfile::tempdir().unwrap();
        assert_outside_git(root.path());
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        {
            let source = Store::open(&expected).unwrap();
            source
                .set_meta(
                    "index_root",
                    root.path().canonicalize().unwrap().to_str().unwrap(),
                )
                .unwrap();
            source
                .insert_symbol("local", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
        }
        let before = directory_bytes(&state);

        let served = Store::open_for_serve(&expected, Some(root.path())).unwrap();
        assert!(served.not_a_repository());
        assert!(served.managed_root().is_none());
        assert_eq!(served.symbol_count().unwrap(), 0);
        drop(served);

        assert_eq!(directory_bytes(&state), before);
    }

    #[cfg(unix)]
    #[test]
    fn managed_serve_open_follows_a_symlink_root_to_a_git_work_tree() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        git_init(root.path());
        let alias_dir = tempfile::tempdir().unwrap();
        let alias = alias_dir.path().join("work");
        symlink(root.path(), &alias).unwrap();
        let expected = alias.join(".mastermind/mmcg.db");

        let managed = Store::open_for_serve(&expected, Some(&alias)).unwrap();
        let canonical_root = root.path().canonicalize().unwrap();
        assert!(!managed.not_a_repository());
        assert_eq!(managed.managed_root(), Some(canonical_root.as_path()));
        assert_eq!(managed.serve_root(), Some(canonical_root.as_path()));
        drop(managed);
        assert!(root.path().join(".mastermind/mmcg.db").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn managed_serve_open_rejects_symlinked_state_and_database() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        symlink(victim.path(), root.path().join(".mastermind")).unwrap();
        let expected = root.path().join(".mastermind/mmcg.db");
        assert!(Store::open_for_serve(&expected, Some(root.path())).is_err());
        assert!(std::fs::read_dir(victim.path()).unwrap().next().is_none());

        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let victim_path = victim.path().join("victim.db");
        {
            let victim_store = Store::open(&victim_path).unwrap();
            victim_store.set_meta("sentinel", "unchanged").unwrap();
        }
        let before = std::fs::read(&victim_path).unwrap();
        let expected = state.join("mmcg.db");
        symlink(&victim_path, &expected).unwrap();
        assert!(Store::open_for_serve(&expected, Some(root.path())).is_err());
        assert_eq!(std::fs::read(&victim_path).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn managed_serve_open_rejects_fifo_without_blocking() {
        use std::os::unix::fs::FileTypeExt;

        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(".mastermind");
        std::fs::create_dir(&state).unwrap();
        let expected = state.join("mmcg.db");
        assert!(Command::new("mkfifo")
            .arg(&expected)
            .status()
            .unwrap()
            .success());
        assert!(std::fs::symlink_metadata(&expected)
            .unwrap()
            .file_type()
            .is_fifo());

        let started = Instant::now();
        assert!(Store::open_for_serve(&expected, Some(root.path())).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn private_snapshot_copy_enforces_size_and_deadline_bounds() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("bounded.db");
        let writer = Store::open(&path).unwrap();
        writer
            .insert_symbol("in_wal", "function", "src/lib.rs", 1, 2, None, None)
            .unwrap();
        let before = directory_bytes(directory.path());

        let too_large = copy_index_snapshot(
            &path,
            SnapshotCopyBudget {
                max_bytes: 1,
                deadline: Instant::now() + Duration::from_secs(1),
            },
        )
        .err()
        .unwrap();
        assert_eq!(
            too_large.sqlite_error_code(),
            Some(rusqlite::ErrorCode::TooBig)
        );

        let timed_out = copy_index_snapshot(
            &path,
            SnapshotCopyBudget {
                max_bytes: u64::MAX,
                deadline: Instant::now(),
            },
        )
        .err()
        .unwrap();
        assert_eq!(
            timed_out.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );

        let timed_out_open = match Store::open_read_only_with_deadline(&path, Some(Instant::now()))
        {
            Ok(_) => panic!("an expired request deadline must stop the WAL snapshot copy"),
            Err(error) => error,
        };
        assert_eq!(
            timed_out_open.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(directory_bytes(directory.path()), before);
        drop(writer);
    }

    #[test]
    fn windows_immutable_uri_paths_reject_unc_and_normalize_drives() {
        assert_eq!(
            String::from_utf8(windows_sqlite_uri_path(r"C:\repo\mmcg.db").unwrap()).unwrap(),
            "/C:/repo/mmcg.db"
        );
        assert_eq!(
            String::from_utf8(windows_sqlite_uri_path(r"\\?\C:\repo\mmcg.db").unwrap()).unwrap(),
            "/C:/repo/mmcg.db"
        );
        assert!(windows_sqlite_uri_path(r"\\server\share\mmcg.db").is_none());
        assert!(windows_sqlite_uri_path(r"\\?\UNC\server\share\mmcg.db").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_vacuum_target_rejects_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let path = PathBuf::from(OsString::from_vec(b"/tmp/snapshot-\xff.db".to_vec()));
        let error = sqlite_vacuum_target(&path).unwrap_err();

        assert!(matches!(error, rusqlite::Error::InvalidPath(value) if value == path));
    }

    #[test]
    fn schema_rebuild_preserves_durable_state_and_removes_legacy_task_cache() {
        let path = tmp_db("schema_rebuild_identity");
        {
            let mut store = Store::open(&path).unwrap();
            store.set_meta("index_root", "/tmp/example-repo").unwrap();
            store
                .replace_project_history(&[ProjectHistoryEntry {
                    path: "CONTEXT.md".into(),
                    kind: "context".into(),
                    title: "Context".into(),
                    body: "durable history".into(),
                }])
                .unwrap();
            store.upsert_file("src/lib.rs", 1, 1).unwrap();
            store
                .insert_symbol("entry", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
            store
                .conn
                .execute_batch(
                    "CREATE VIRTUAL TABLE task_specs_fts USING fts5(path, title, body);
                     INSERT INTO task_specs_fts(path, title, body)
                     VALUES ('.mastermind/tasks/001-legacy/spec.md', 'Legacy', 'stale cache');",
                )
                .unwrap();
            store.set_meta("schema_version", "8").unwrap();
        }

        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.meta_value("schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION)
        );
        assert_eq!(
            store.meta_value("index_root").unwrap().as_deref(),
            Some("/tmp/example-repo")
        );
        assert_eq!(store.file_count().unwrap(), 0);
        assert_eq!(store.symbol_count().unwrap(), 0);
        assert_eq!(store.project_history_count().unwrap(), 1);
        let legacy_task_cache_exists: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'table' AND name = 'task_specs_fts'
                 )",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!legacy_task_cache_exists);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn insert_and_search() {
        let path = tmp_db("insert_and_search");
        let store = Store::open(&path).unwrap();
        let id = store
            .insert_symbol("foo", "function", "a.py", 1, 5, Some("def foo()"), None)
            .unwrap();
        assert!(id > 0);

        let found = store.search_symbols("foo", None, None).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "foo");
        assert_eq!(found[0].kind, "function");

        let none = store.search_symbols("bar", None, None).unwrap();
        assert!(none.is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn definition_count_counts_same_named_non_module_defs() {
        let path = tmp_db("definition_count");
        let store = Store::open(&path).unwrap();
        store
            .insert_symbol("get", "method", "a.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_symbol("get", "method", "b.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_symbol("unique", "function", "c.rs", 1, 2, None, None)
            .unwrap();
        assert_eq!(store.definition_count("get").unwrap(), 2);
        assert_eq!(store.definition_count("unique").unwrap(), 1);
        assert_eq!(store.definition_count("missing").unwrap(), 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn callers_and_callees() {
        let path = tmp_db("callers_and_callees");
        let store = Store::open(&path).unwrap();
        let foo = store
            .insert_symbol("foo", "function", "a.py", 1, 5, None, None)
            .unwrap();
        let bar = store
            .insert_symbol("bar", "function", "a.py", 10, 15, None, None)
            .unwrap();
        // foo calls bar
        store
            .insert_edge(foo, Some(bar), "bar", "calls", 3)
            .unwrap();

        let callers = store.callers_of("bar", None, None).unwrap();
        assert_eq!(callers.len(), 1);
        assert_eq!(callers[0].name, "foo");

        let callees = store.callees_of(foo, None).unwrap();
        assert_eq!(callees.len(), 1);
        assert_eq!(callees[0].0, "bar");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn edge_kind_filter() {
        let path = tmp_db("edge_kind_filter");
        let store = Store::open(&path).unwrap();
        let module = store
            .insert_symbol("<module>", "module", "x.py", 1, 1, None, None)
            .unwrap();
        let caller = store
            .insert_symbol("caller_fn", "function", "x.py", 10, 15, None, None)
            .unwrap();
        // Module imports `target`; caller_fn calls it. Same to_name, different kinds.
        store
            .insert_edge(module, None, "target", "imports", 2)
            .unwrap();
        store
            .insert_edge(caller, None, "target", "calls", 12)
            .unwrap();

        // Default (None) → 'calls' only — finds caller_fn, not module.
        let default_callers = store.callers_of("target", None, None).unwrap();
        assert_eq!(default_callers.len(), 1);
        assert_eq!(default_callers[0].name, "caller_fn");

        // edge_kind = 'imports' — finds module, not caller_fn.
        let import_callers = store.callers_of("target", None, Some("imports")).unwrap();
        assert_eq!(import_callers.len(), 1);
        assert_eq!(import_callers[0].name, "<module>");

        // callees: caller_fn calls target via 'calls'; module imports target via 'imports'
        let caller_callees = store.callees_of(caller, None).unwrap();
        assert_eq!(caller_callees.len(), 1);
        assert_eq!(caller_callees[0].0, "target");

        let module_imports = store.callees_of(module, Some("imports")).unwrap();
        assert_eq!(module_imports.len(), 1);
        assert_eq!(module_imports[0].0, "target");

        // module has no 'calls' edges
        let module_calls = store.callees_of(module, None).unwrap();
        assert!(module_calls.is_empty());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn unreferenced_excludes_known_entry_points_decorated_functions_and_tests() {
        let path = tmp_db("unreferenced_excludes_decorated");
        let store = Store::open(&path).unwrap();
        // Direct insert — insert_symbol can't set the decorators column.
        // 3 functions, none called by anything.
        let conn = &store.conn;
        conn.execute(
            "INSERT INTO symbols(name, kind, file_path, line_start, line_end, signature, parent_id, language, decorators)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params!["plain_dead", "function", "src/lib.py", 1, 3, None::<&str>, None::<i64>, "python", None::<&str>],
        ).unwrap();
        conn.execute(
            "INSERT INTO symbols(name, kind, file_path, line_start, line_end, signature, parent_id, language, decorators)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params!["db", "function", "src/fixtures.py", 10, 12, None::<&str>, None::<i64>, "python", ",pytest.fixture,"],
        ).unwrap();
        conn.execute(
            "INSERT INTO symbols(name, kind, file_path, line_start, line_end, signature, parent_id, language, decorators)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params!["test_foo", "function", "tests/test_lib.py", 5, 7, None::<&str>, None::<i64>, "python", None::<&str>],
        ).unwrap();
        conn.execute(
            "INSERT INTO symbols(name, kind, file_path, line_start, line_end, signature, parent_id, language, decorators)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params!["Main", "function", "src/program.cs", 1, 3, None::<&str>, None::<i64>, "csharp", None::<&str>],
        ).unwrap();
        for (name, file) in [
            ("tested_total", "src/inspector.py"),
            ("test_helper", "src/contest.py"),
        ] {
            conn.execute(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end, language)
                 VALUES (?1, 'function', ?2, 1, 3, 'python')",
                params![name, file],
            )
            .unwrap();
        }
        store.ensure_production_classification().unwrap();

        let unref = store.unreferenced(None, None).unwrap();
        let names: Vec<&str> = unref.iter().map(|s| s.name.as_str()).collect();
        // plain_dead survives — unreferenced, no decorator, no test pattern.
        assert!(
            names.contains(&"plain_dead"),
            "plain_dead is genuinely unreferenced"
        );
        // db filtered — pytest.fixture decorator.
        assert!(
            !names.contains(&"db"),
            "db is filtered by @pytest.fixture decorator"
        );
        // test_foo filtered — test_* in test file.
        assert!(
            !names.contains(&"test_foo"),
            "test_foo is filtered by pytest convention"
        );
        assert!(
            !names.contains(&"Main"),
            "conventional main entry points are not dead-code candidates"
        );
        // Only a `test_` prefix in a test path marks a test, not substrings.
        assert!(names.contains(&"tested_total"), "{names:?}");
        assert!(names.contains(&"test_helper"), "{names:?}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn incoming_aggregations_share_work_across_compatible_definitions() {
        let path = tmp_db("incoming_compatible_groups");
        let store = Store::open(&path).unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for index in 0..300 {
            store
                .insert_symbol(
                    "execute",
                    "method",
                    &format!("src/{index}.rs"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
            let caller = store
                .insert_symbol(
                    &format!("caller_{index}"),
                    "function",
                    "entry.rs",
                    index + 1,
                    index + 1,
                    None,
                    None,
                )
                .unwrap();
            store
                .insert_edge(caller, None, "execute", "calls", index + 1)
                .unwrap();
        }
        store
            .conn
            .execute("UPDATE edges SET target_kind = 'method'", [])
            .unwrap();
        store.conn.execute_batch("COMMIT").unwrap();
        let budget = WorkBudget {
            deadline: None,
            op_ticks: Some(300),
        };
        let unreferenced = store
            .with_work_budget(budget, || store.unreferenced(Some("method"), None))
            .unwrap();
        assert!(unreferenced.is_empty());
        let degrees = store
            .with_work_budget(budget, || {
                store
                    .centrality_bounded(None, None, Some("method"), 300)
                    .map(|(_, rows)| rows)
            })
            .unwrap();
        assert_eq!(degrees.len(), 300);
        assert!(degrees.iter().all(|(_, degree, _)| *degree == 300));
        let files = store
            .with_work_budget(budget, || {
                store.file_in_degrees_scoped("", "root", false, 300)
            })
            .unwrap();
        assert_eq!(files.len(), 300);
        assert!(files.iter().all(|row| row.in_degree == 300));
    }

    #[test]
    fn unreferenced_excludes_called() {
        let path = tmp_db("unreferenced_excludes_called");
        let store = Store::open(&path).unwrap();
        let _module = store
            .insert_symbol("<module>", "module", "x.py", 1, 1, None, None)
            .unwrap();
        let foo = store
            .insert_symbol("foo", "function", "x.py", 5, 10, None, None)
            .unwrap();
        let _bar = store
            .insert_symbol("bar", "function", "x.py", 12, 16, None, None)
            .unwrap();
        let _orphan = store
            .insert_symbol("orphan", "function", "x.py", 20, 22, None, None)
            .unwrap();
        // foo calls bar — bar referenced; foo and orphan have no incoming edges.
        store.insert_edge(foo, None, "bar", "calls", 7).unwrap();

        let unref = store.unreferenced(None, None).unwrap();
        let names: Vec<&str> = unref.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"foo"),
            "foo has no callers — should be unreferenced"
        );
        assert!(names.contains(&"orphan"), "orphan never referenced");
        assert!(
            !names.contains(&"bar"),
            "bar is called by foo — should NOT be unreferenced"
        );
        assert!(
            !names.contains(&"<module>"),
            "module pseudo-symbols excluded"
        );

        // Filter by kind
        let funcs_only = store.unreferenced(Some("function"), None).unwrap();
        assert_eq!(funcs_only.len(), 2); // foo, orphan
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn bounded_unreferenced_applies_scope_production_and_limit_in_sql() {
        let path = tmp_db("bounded_unreferenced");
        let store = Store::open(&path).unwrap();
        for (name, file) in [
            ("alpha", "src/core/a.rs"),
            ("beta", "src/core/b.rs"),
            ("gamma", "src/core/c.rs"),
            ("fixture_one", "src/core/tests/one.rs"),
            ("fixture_two", "src/core/fixtures/two.rs"),
            ("outside", "src/other.rs"),
        ] {
            store
                .insert_symbol(name, "function", file, 1, 2, None, None)
                .unwrap();
        }

        let (all_total, all_rows) = store
            .unreferenced_bounded(None, None, "src/core", "directory", false, 2)
            .unwrap();
        assert_eq!(all_total, 5);
        assert_eq!(all_rows.len(), 2);

        let (production_total, production_rows) = store
            .unreferenced_bounded(None, None, "src/core", "directory", true, 2)
            .unwrap();
        assert_eq!(production_total, 3);
        assert_eq!(production_rows.len(), 2);
        assert!(production_rows
            .iter()
            .all(|symbol| symbol.file_path.starts_with("src/core/")
                && is_production_path(&symbol.file_path)));
        let (zero_limit_total, zero_limit_rows) = store
            .unreferenced_bounded(None, None, "src/core", "directory", false, 0)
            .unwrap();
        assert_eq!(zero_limit_total, all_total);
        assert!(zero_limit_rows.is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn api_surface_external_only() {
        let path = tmp_db("api_surface_external_only");
        let store = Store::open(&path).unwrap();
        // pub_fn in src/api/, called from src/main.rs (OUTSIDE prefix).
        let main_mod = store
            .insert_symbol("<module>", "module", "src/main.rs", 1, 1, None, None)
            .unwrap();
        let _pub_fn = store
            .insert_symbol("pub_fn", "function", "src/api/lib.rs", 3, 5, None, None)
            .unwrap();
        store
            .insert_edge(main_mod, None, "pub_fn", "calls", 10)
            .unwrap();

        // internal_fn in src/api/, called only from src/api/util.rs (INSIDE prefix).
        let util_mod = store
            .insert_symbol("<module>", "module", "src/api/util.rs", 1, 1, None, None)
            .unwrap();
        let _internal_fn = store
            .insert_symbol(
                "internal_fn",
                "function",
                "src/api/lib.rs",
                8,
                10,
                None,
                None,
            )
            .unwrap();
        store
            .insert_edge(util_mod, None, "internal_fn", "calls", 5)
            .unwrap();

        let surface = store.api_surface("src/api/", None).unwrap();
        let names: Vec<&str> = surface.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"pub_fn"),
            "called from src/main.rs (outside prefix)"
        );
        assert!(
            !names.contains(&"internal_fn"),
            "only called from inside src/api/"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_transitive() {
        let path = tmp_db("impact_transitive");
        let store = Store::open(&path).unwrap();
        // a -> b -> c
        let a = store
            .insert_symbol("a", "function", "x.py", 1, 5, None, None)
            .unwrap();
        let b = store
            .insert_symbol("b", "function", "x.py", 10, 15, None, None)
            .unwrap();
        let c = store
            .insert_symbol("c", "function", "x.py", 20, 25, None, None)
            .unwrap();
        store.insert_edge(a, Some(b), "b", "calls", 3).unwrap();
        store.insert_edge(b, Some(c), "c", "calls", 12).unwrap();

        // impact of c should include b (depth 1) and a (depth 2).
        let imp = store
            .impact_of_many_bounded(&["c".to_string()], 5, 5001, None)
            .map(|(_, rows)| rows)
            .unwrap();
        let names: Vec<&str> = imp.iter().map(|row| row.symbol.name.as_str()).collect();
        assert!(names.contains(&"b"));
        assert!(names.contains(&"a"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn centrality_ranks_by_in_degree() {
        let path = tmp_db("centrality_basic");
        let store = Store::open(&path).unwrap();
        // popular has 3 distinct callers; medium has 1; lonely has 0.
        let popular = store
            .insert_symbol("popular", "function", "x.py", 1, 5, None, None)
            .unwrap();
        let medium = store
            .insert_symbol("medium", "function", "x.py", 10, 15, None, None)
            .unwrap();
        let _lonely = store
            .insert_symbol("lonely", "function", "x.py", 20, 25, None, None)
            .unwrap();
        let c1 = store
            .insert_symbol("c1", "function", "x.py", 30, 35, None, None)
            .unwrap();
        let c2 = store
            .insert_symbol("c2", "function", "x.py", 40, 45, None, None)
            .unwrap();
        let c3 = store
            .insert_symbol("c3", "function", "x.py", 50, 55, None, None)
            .unwrap();
        // Same caller twice → still in_degree=1 (DISTINCT callers).
        store
            .insert_edge(c1, Some(popular), "popular", "calls", 31)
            .unwrap();
        store
            .insert_edge(c1, Some(popular), "popular", "calls", 32)
            .unwrap();
        store
            .insert_edge(c2, Some(popular), "popular", "calls", 41)
            .unwrap();
        store
            .insert_edge(c3, Some(popular), "popular", "calls", 51)
            .unwrap();
        store
            .insert_edge(c1, Some(medium), "medium", "calls", 33)
            .unwrap();

        let ranked = store
            .centrality_bounded(None, None, None, 10)
            .map(|(_, rows)| rows)
            .unwrap();
        let by_name: std::collections::HashMap<&str, u32> = ranked
            .iter()
            .map(|(s, deg, _coll)| (s.name.as_str(), *deg))
            .collect();
        assert_eq!(
            by_name["popular"], 3,
            "3 distinct callers, dup call ignored"
        );
        assert_eq!(by_name["medium"], 1);
        assert!(ranked.iter().all(|(_, _, coll)| *coll == 1));
        // lonely has zero callers — excluded by the JOIN.
        assert!(!by_name.contains_key("lonely"));
        assert_eq!(ranked[0].0.name, "popular");

        let (total, bounded) = store.centrality_bounded(None, None, None, 1).unwrap();
        assert_eq!(total, 2);
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0].0.name, "popular");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn project_history_search_is_filterable_and_wholesale() {
        let path = tmp_db("project_history_fts");
        let mut store = Store::open(&path).unwrap();
        let entries = vec![
            ProjectHistoryEntry {
                path: "CONTEXT.md".into(),
                kind: "context".into(),
                title: "Project context".into(),
                body: "Decision: use an idempotency key at the runtime boundary.".into(),
            },
            ProjectHistoryEntry {
                path: ".mastermind/tasks/_lessons.md".into(),
                kind: "lesson".into(),
                title: "Lessons".into(),
                body: "A prior token bucket attempt failed under clock skew.".into(),
            },
        ];
        store.replace_project_history(&entries).unwrap();
        assert_eq!(store.project_history_count().unwrap(), 2);

        let all = store.search_project_history("token", None, 10).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].kind, "lesson");
        assert_eq!(all[0].matched_terms, ["token"]);

        let (total, bounded) = store
            .search_project_history_bounded("boundary OR failed", None, 1)
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(bounded.len(), 1);

        let stemmed = store
            .search_project_history("idempotent", None, 10)
            .unwrap();
        assert_eq!(stemmed.len(), 1);
        assert_eq!(stemmed[0].matched_terms, ["idempotency"]);

        let filtered = store
            .search_project_history("token", Some("context"), 10)
            .unwrap();
        assert!(filtered.is_empty());
        assert!(store
            .search_project_history("   ", None, 10)
            .unwrap()
            .is_empty());

        store
            .replace_project_history(&[ProjectHistoryEntry {
                path: "CONTEXT.md".into(),
                kind: "context".into(),
                title: "Collision".into(),
                body: "token \u{001e}forged_history_excerpt\u{001f}".into(),
            }])
            .unwrap();
        let collision = store.search_project_history("token", None, 10).unwrap();
        assert_eq!(collision.len(), 1);
        assert!(collision[0].matched_terms.is_empty());

        store.replace_project_history(&entries[..1]).unwrap();
        assert_eq!(store.project_history_count().unwrap(), 1);
        assert!(store
            .search_project_history("clock skew", None, 10)
            .unwrap()
            .is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn hyphenated_search_retains_counts_filters_and_context_candidates() {
        let path = tmp_db("hyphenated_search_projections");
        let mut store = Store::open(&path).unwrap();
        store
            .replace_project_history(&[
                ProjectHistoryEntry {
                    path: "CONTEXT.md".into(),
                    kind: "context".into(),
                    title: "Context".into(),
                    body: "## Decision log\n### Loading\n- **Decision:** Cold-load reserves memory.\n- **Status:** active\n".into(),
                },
                ProjectHistoryEntry {
                    path: ".mastermind/tasks/001-loading/spec.md".into(),
                    kind: "task".into(),
                    title: "Loading".into(),
                    body: "Cold-load must respect admission.".into(),
                },
                ProjectHistoryEntry {
                    path: "docs/loading.md".into(),
                    kind: "documentation".into(),
                    title: "Loading".into(),
                    body: "Cold-load uses the shared loader.".into(),
                },
            ])
            .unwrap();
        let (document_total, documents) = store
            .search_document_sections_bounded("cold-load", 1)
            .unwrap();
        assert_eq!(document_total, 3);
        assert_eq!(documents.len(), 1);
        let (history_total, history) = store
            .search_project_history_bounded("cold-load", None, 1)
            .unwrap();
        assert_eq!(history_total, 2);
        assert_eq!(history.len(), 1);
        let tasks = store
            .search_project_history("cold-load", Some("task"), 10)
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].path, ".mastermind/tasks/001-loading/spec.md");
        let (_, context_total, unsafe_omitted, sections) = store
            .project_context_sections(Some("cold-load"), 1)
            .unwrap();
        assert_eq!(context_total, 1);
        assert_eq!(unsafe_omitted, 0);
        assert_eq!(sections.len(), 1);
        let (claim_total, claims) = store
            .project_claim_candidates(Some("cold-load"), 1)
            .unwrap();
        assert_eq!(claim_total, 1);
        assert_eq!(claims[0].statement, "Cold-load reserves memory.");
        assert_eq!(claims[0].review_status, "unknown");
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn project_claim_replacement_rolls_back_history_and_token_on_failure() {
        let path = tmp_db("project_claim_atomic");
        let mut store = Store::open(&path).unwrap();
        let entry = |statement: &str| ProjectHistoryEntry {
            path: "CONTEXT.md".into(),
            kind: "context".into(),
            title: "Context".into(),
            body: format!(
                "## Decision log\n### Storage\n- **Decision:** {statement}\n- **Status:** active\n"
            ),
        };
        store
            .replace_project_history_snapshot(&[entry("Keep Markdown.")], 0, false, "first")
            .unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_project_claim BEFORE INSERT ON project_claim \
                 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
            )
            .unwrap();
        assert!(store
            .replace_project_history_snapshot(&[entry("Use SQLite.")], 0, false, "second")
            .is_err());
        assert_eq!(
            store
                .meta_value("project_history_inventory_token")
                .unwrap()
                .as_deref(),
            Some("first")
        );
        assert_eq!(
            store
                .search_project_history("Markdown", None, 10)
                .unwrap()
                .len(),
            1
        );
        let (_, claims) = store.project_claim_candidates(None, 10).unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].statement, "Keep Markdown.");
        store
            .conn
            .execute_batch("DROP TRIGGER reject_project_claim")
            .unwrap();
        store
            .replace_project_history_snapshot(&[], 0, false, "third")
            .unwrap();
        assert_eq!(store.project_claim_candidates(None, 10).unwrap().0, 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn tarjan_finds_simple_cycle() {
        // A → B → A : one cycle of size 2
        let mut adj: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        adj.insert("A".into(), vec!["B".into()]);
        adj.insert("B".into(), vec!["A".into()]);
        let sccs = super::tarjan_scc(&adj);
        let cycle: Vec<&Vec<String>> = sccs.iter().filter(|c| c.len() >= 2).collect();
        assert_eq!(cycle.len(), 1);
        assert_eq!(cycle[0], &vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn tarjan_distinguishes_cycles_from_dag() {
        // X → Y → Z + B → C → B (only B,C cycle)
        let mut adj: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        adj.insert("X".into(), vec!["Y".into()]);
        adj.insert("Y".into(), vec!["Z".into()]);
        adj.insert("B".into(), vec!["C".into()]);
        adj.insert("C".into(), vec!["B".into()]);
        let sccs: Vec<Vec<String>> = super::tarjan_scc(&adj)
            .into_iter()
            .filter(|c| c.len() >= 2)
            .collect();
        assert_eq!(sccs.len(), 1);
        assert_eq!(sccs[0], vec!["B".to_string(), "C".to_string()]);
    }

    #[test]
    fn tarjan_handles_three_cycle() {
        // A → B → C → A
        let mut adj: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        adj.insert("A".into(), vec!["B".into()]);
        adj.insert("B".into(), vec!["C".into()]);
        adj.insert("C".into(), vec!["A".into()]);
        let sccs: Vec<Vec<String>> = super::tarjan_scc(&adj)
            .into_iter()
            .filter(|c| c.len() >= 2)
            .collect();
        assert_eq!(sccs.len(), 1);
        assert_eq!(
            sccs[0],
            vec!["A".to_string(), "B".to_string(), "C".to_string()]
        );
    }

    #[test]
    fn dependency_cycle_members_ignore_unrelated_graph_size_and_follow_bridges() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store
            .conn
            .execute_batch(
                "BEGIN;
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 225)
             INSERT INTO symbols(id, name, kind, file_path, line_start, line_end)
             SELECT n, 'unrelated', 'module', 'unrelated/' || n || '.py', 1, 1 FROM ids;
             INSERT INTO edges(from_id, to_name, kind, line)
             SELECT id, 'unrelated', 'imports', 1 FROM symbols;
             INSERT INTO symbols(id, name, kind, file_path, line_start, line_end) VALUES
                 (226, 'a', 'module', 'a.py', 1, 1),
                 (227, 'bridge', 'module', 'bridge.py', 1, 1),
                 (228, 'b', 'module', 'b.py', 1, 1),
                 (229, 'entry', 'module', 'entry.py', 1, 1);
             INSERT INTO edges(from_id, to_name, kind, line) VALUES
                 (226, 'bridge', 'imports', 1), (227, 'b', 'imports', 1),
                 (228, 'a', 'imports', 1), (229, 'a', 'imports', 1);
             COMMIT;",
            )
            .unwrap();
        assert_eq!(store.dependency_cycles(None, 2).unwrap(), (vec![], true));
        assert_eq!(
            store
                .dependency_cycle_members(&[
                    "entry.py".into(),
                    "b.py".into(),
                    "a.py".into(),
                    "a.py".into(),
                    "missing.py".into(),
                ])
                .unwrap(),
            (vec!["a.py".into(), "b.py".into()], false)
        );
    }

    #[test]
    fn dependency_cycle_members_exhaust_the_short_side_of_either_chain_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        // Repeated imports make each neighbor query consume SQLite progress ticks.
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 128)
             INSERT INTO symbols(id, name, kind, file_path, line_start, line_end)
             SELECT n, 'node' || n, 'module', 'chain/' || n, 1, 1 FROM ids;
             INSERT INTO edges(from_id, to_name, kind, line)
             SELECT source.id, 'node' || (source.id + 1), 'imports', 1
             FROM symbols source CROSS JOIN symbols repeated_import WHERE source.id < 128;",
            )
            .unwrap();
        store.set_default_work_budget(WorkBudget {
            deadline: None,
            op_ticks: Some(10),
        });
        assert_eq!(
            store
                .dependency_cycle_members(&["chain/1".into(), "chain/128".into()])
                .unwrap(),
            (vec![], false)
        );
    }

    #[test]
    fn cpp_cycle_members_find_early_witnesses_before_unrelated_include_limits() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store
            .conn
            .execute_batch(
                "BEGIN;
             INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end) VALUES
                 (1, 'a', 'module', 'a.h', 'cpp', 1, 1),
                 (2, 'b', 'module', 'b.h', 'cpp', 1, 1);
             INSERT INTO edges(from_id, to_name, to_path, kind, line) VALUES
                 (1, 'b.h', 'b.h::*', 'imports', 1),
                 (2, 'a.h', 'a.h::*', 'imports', 1);
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 50000)
             INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end)
             SELECT n + 2, 'decoy', 'module', 'z/' || n || '.h', 'cpp', 1, 1 FROM ids;
             INSERT INTO edges(from_id, to_name, to_path, kind, line)
             SELECT id, 'missing.h', 'missing.h::*', 'imports', 1 FROM symbols WHERE id > 2;
             COMMIT;",
            )
            .unwrap();
        assert_eq!(
            store
                .dependency_cycle_members(&["a.h".into(), "b.h".into()])
                .unwrap(),
            (vec!["a.h".into(), "b.h".into()], false)
        );
    }

    #[test]
    fn cpp_cycle_members_find_late_witness_after_cache_count_or_byte_capacity() {
        let mut outcomes = Vec::new();
        for (count, padding) in [(17_000, String::new()), (2_200, "x".repeat(1_400))] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path().join("cycles.db")).unwrap();
            store
                .conn
                .execute_batch(
                    "BEGIN;
                 INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end) VALUES
                     (1, 'a', 'module', 'a.h', 'cpp', 1, 1),
                     (2, 'b', 'module', 'z/b.h', 'cpp', 1, 1);
                 INSERT INTO edges(from_id, to_name, to_path, kind, line) VALUES
                     (1, 'b.h', 'z/b.h::*', 'imports', 1),
                     (2, 'a.h', 'a.h::*', 'imports', 1);",
                )
                .unwrap();
            store
                .conn
                .execute(
                    "WITH RECURSIVE ids(n) AS
                     (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < ?1)
                 INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end)
                 SELECT n + 2, 'decoy', 'module', 'd/' || ?2 || n || '.cc', 'cpp', 1, 1 FROM ids",
                    params![count, padding],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO edges(from_id, to_name, to_path, kind, line)
                 SELECT id, 'missing.h', 'h/' || ?1 || (id - 2) || '.h::*', 'imports', 1
                 FROM symbols WHERE id > 2",
                    params![padding],
                )
                .unwrap();
            store.conn.execute_batch("COMMIT").unwrap();
            outcomes.push(store.dependency_cycle_members(&["a.h".into()]).unwrap());
        }
        assert_eq!(outcomes, vec![(vec!["a.h".into()], false); 2]);
    }

    #[test]
    fn cpp_cycle_members_do_not_rescan_unrelated_includes_for_each_reverse_step() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store
            .conn
            .execute_batch(
                "BEGIN;
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 20000)
             INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end)
             SELECT n, 'decoy', 'module', 'decoys/' || n || '.h', 'cpp', 1, 1 FROM ids;
             INSERT INTO edges(from_id, to_name, to_path, kind, line)
             SELECT id, 'missing.h', 'missing.h::*', 'imports', 1 FROM symbols;
             WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 12)
             INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end)
             SELECT n + 20000, 'chain', 'module', 'chain/' || n || '.h', 'cpp', 1, 1 FROM ids;
             INSERT INTO edges(from_id, to_name, to_path, kind, line)
             SELECT id, (id - 19999) || '.h', 'chain/' || (id - 19999) || '.h::*', 'imports', 1
             FROM symbols WHERE id > 20000 AND id < 20012;
             INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end) VALUES
                 (20013, 'a', 'module', 'a.h', 'cpp', 1, 1),
                 (20014, 'b', 'module', 'b.h', 'cpp', 1, 1);
             INSERT INTO edges(from_id, to_name, to_path, kind, line) VALUES
                 (20013, 'b.h', 'b.h::*', 'imports', 1),
                 (20014, 'a.h', 'a.h::*', 'imports', 1);
             COMMIT;",
            )
            .unwrap();
        assert_eq!(
            store
                .dependency_cycle_members(&["a.h".into(), "b.h".into(), "chain/6.h".into()])
                .unwrap(),
            (vec!["a.h".into(), "b.h".into()], false)
        );
    }

    #[test]
    fn dependency_cycle_members_keep_reachability_separate_for_each_root() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO symbols(id, name, kind, file_path, line_start, line_end) VALUES
                 (1, 'a', 'module', 'a.py', 1, 1),
                 (2, 'x', 'module', 'x.py', 1, 1),
                 (3, 'b', 'module', 'b.py', 1, 1);
             INSERT INTO edges(from_id, to_name, kind, line) VALUES
                 (1, 'x', 'imports', 1), (2, 'b', 'imports', 1),
                 (3, 'b', 'imports', 1);",
            )
            .unwrap();
        assert_eq!(
            store
                .dependency_cycle_members(&["a.py".into(), "b.py".into()])
                .unwrap(),
            (vec![], false)
        );
    }

    #[test]
    fn dependency_cycle_members_preserve_cpp_resolution_in_both_directions() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store.conn.execute_batch(
            "INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end) VALUES
                 (1, 'a', 'module', 'src/a.h', 'cpp', 1, 1),
                 (2, 'b', 'module', 'b.h', 'cpp', 1, 1),
                 (3, 'b', 'module', 'src/b.h', 'cpp', 1, 1),
                 (4, 'literal', 'module', 'one/Pkg/a_%.h', 'cpp', 1, 1),
                 (5, 'literal', 'module', 'two/pkg/A_%.H', 'cpp', 1, 1),
                 (6, 'decoy', 'module', 'three/Pkg/axb.h', 'cpp', 1, 1),
                 (7, 'decoy', 'module', 'four/Pkg/a_x.h', 'cpp', 1, 1),
                 (8, 'using_target', 'module', 'using.h', 'cpp', 1, 1),
                 (9, 'exact_decoy', 'module', 'other/b.h', 'cpp', 1, 1),
                 (10, 'duplicate', 'module', 'src/a.h', 'cpp', 1, 1);
             INSERT INTO edges(from_id, to_name, to_path, kind, line) VALUES
                 (1, 'b.h', 'b.h::*', 'imports', 1),
                 (3, 'a.h', '../src/./a.h::*', 'imports', 1),
                 (3, '.', '../src/a.h/.::*', 'imports', 1),
                 (3, 'a.h', '..\\src\\a.h::*', 'imports', 1),
                 (10, 'b.h', 'b.h::*', 'imports', 1),
                 (1, 'a_%.h', 'Pkg/a_%.h::*', 'imports', 1),
                 (4, 'a.h', '../../src/a.h::*', 'imports', 1),
                 (1, 'using_target', 'name::using_target', 'imports', 1),
                 (1, '*', 'using.h::*', 'imports', 1);"
        ).unwrap();
        let expected = BTreeSet::from([
            ("src/a.h".to_string(), "b.h".to_string()),
            ("src/a.h".into(), "src/b.h".into()),
            ("src/a.h".into(), "one/Pkg/a_%.h".into()),
            ("src/a.h".into(), "two/pkg/A_%.H".into()),
            ("src/b.h".into(), "src/a.h".into()),
            ("one/Pkg/a_%.h".into(), "src/a.h".into()),
        ]);
        assert_eq!(
            store.cpp_include_pairs(None, 100, false).unwrap(),
            (expected.clone(), false)
        );
        let files: Vec<String> = store
            .conn
            .prepare("SELECT file_path FROM symbols ORDER BY file_path")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<SqlResult<_>>()
            .unwrap();
        for file in &files {
            for reverse in [false, true] {
                let mut actual = BTreeSet::new();
                let mut search = CycleSearch::default();
                store
                    .dependency_cycle_neighbors(file, reverse, &mut search, &mut |neighbor| {
                        actual.insert(neighbor.to_string());
                        false
                    })
                    .unwrap();
                assert!(!search.incomplete);
                let expected_neighbors: BTreeSet<_> = expected
                    .iter()
                    .filter_map(|(from, to)| {
                        if reverse && to == file {
                            Some(from.clone())
                        } else if !reverse && from == file {
                            Some(to.clone())
                        } else {
                            None
                        }
                    })
                    .collect();
                assert_eq!(actual, expected_neighbors, "file={file} reverse={reverse}");
            }
        }
        assert_eq!(
            store.dependency_cycle_members(&["src/a.h".into()]).unwrap(),
            (vec!["src/a.h".into()], false)
        );
        let (global, incomplete) = store.dependency_cycles(None, 2).unwrap();
        assert!(!incomplete);
        let members: BTreeSet<_> = global.into_iter().flatten().collect();
        assert_eq!(
            store.dependency_cycle_members(&files).unwrap(),
            (members.into_iter().collect(), false)
        );
    }

    #[test]
    fn cpp_cycle_reverse_lookup_keeps_work_limits_hard_and_cache_capacity_soft() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO symbols(id, name, kind, file_path, language, line_start, line_end)
             VALUES (1, 'source', 'module', 'source.h', 'cpp', 1, 1);
             INSERT INTO edges(from_id, to_name, to_path, kind, line)
             VALUES (1, 'missing.h', 'missing.h::*', 'imports', 1);",
            )
            .unwrap();
        let mut search = CycleSearch {
            work: DEPENDENCY_CYCLE_PAIR_LIMIT,
            ..CycleSearch::default()
        };
        store
            .dependency_cycle_reverse_includes("source.h", &mut search, &mut |_| false)
            .unwrap();
        assert!(search.incomplete);
        assert!(search.cpp_reverse.is_none());

        let mut search = CycleSearch::default();
        let exact = "é".repeat(DEPENDENCY_CYCLE_PATH_BYTES / 2);
        assert!(search.retain(&exact).is_some());
        store
            .dependency_cycle_reverse_includes("source.h", &mut search, &mut |_| false)
            .unwrap();
        assert!(!search.incomplete);
        assert!(search.cache_disabled);
        assert!(search.cpp_reverse.is_none());
        assert!(search.paths.contains(exact.as_str()));
        assert!(search.retain("over-limit").is_none());
        assert!(search.incomplete);
    }

    #[test]
    fn cycle_cache_promotions_survive_eviction_for_traversal_capacity() {
        let mut search = CycleSearch::default();
        let promoted = search.cache_retain("promoted.h").unwrap();
        assert!(Rc::ptr_eq(&promoted, &search.retain("promoted.h").unwrap()));
        let filling = "x".repeat(DEPENDENCY_CYCLE_PATH_BYTES - promoted.len());
        let cached = search.cache_retain(&filling).unwrap();
        search.cpp_reverse = Some(BTreeMap::from([(
            cached.clone(),
            vec![(cached.clone(), cached)],
        )]));
        assert!(search.retain("new-traversal.h").is_some());
        assert!(!search.incomplete);
        assert!(search.cache_disabled);
        assert!(search.cpp_reverse.is_none());
        assert!(search.cache_paths.is_empty());
        assert_eq!(search.cache_bytes, 0);
        assert!(search.paths.contains("promoted.h"));
        assert!(search.paths.contains("new-traversal.h"));
        assert_eq!(
            search.path_bytes,
            "promoted.h".len() + "new-traversal.h".len()
        );
        assert!(search.cache_retain("cannot-restart").is_none());
    }

    #[test]
    fn cycle_lookup_releases_owned_read_transactions_and_preserves_the_callers_transaction() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        let files = ["source.h".into()];
        assert_eq!(
            store.dependency_cycle_members(&files).unwrap(),
            (vec![], false)
        );
        assert!(store.conn.is_autocommit());
        let transaction = store.conn.unchecked_transaction().unwrap();
        assert_eq!(
            store.dependency_cycle_members(&files).unwrap(),
            (vec![], false)
        );
        assert!(!store.conn.is_autocommit());
        transaction.rollback().unwrap();
        store.conn.execute_batch("DROP TABLE edges").unwrap();
        assert!(store.dependency_cycle_members(&files).is_err());
        assert!(store.conn.is_autocommit());

        let transaction = store.conn.unchecked_transaction().unwrap();
        assert!(store.dependency_cycle_members(&files).is_err());
        assert!(!store.conn.is_autocommit());
        transaction.rollback().unwrap();
        assert!(store.conn.is_autocommit());
    }

    #[test]
    fn dependency_cycle_search_limits_admit_exact_boundaries() {
        let mut search = CycleSearch::default();
        for _ in 0..DEPENDENCY_CYCLE_PAIR_LIMIT {
            assert!(search.step());
        }
        assert!(!search.incomplete);
        assert!(!search.step());
        assert!(search.incomplete);

        let mut search = CycleSearch::default();
        for index in 0..DEPENDENCY_CYCLE_FILE_LIMIT {
            assert!(search.retain(&index.to_string()).is_some());
        }
        assert!(search.retain("0").is_some());
        assert!(!search.incomplete);
        assert!(search.retain("over-limit").is_none());
        assert!(search.incomplete);

        let mut search = CycleSearch::default();
        let exact = "é".repeat(DEPENDENCY_CYCLE_PATH_BYTES / 2);
        assert!(search.retain(&exact).is_some());
        assert_eq!(search.path_bytes, DEPENDENCY_CYCLE_PATH_BYTES);
        assert!(search.retain(&exact).is_some());
        assert!(!search.incomplete);
        assert!(search.retain("x").is_none());
        assert!(search.incomplete);
    }

    #[test]
    fn dependency_cycle_members_discard_earlier_witnesses_when_later_roots_exceed_limits() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        store
            .conn
            .execute_batch(
                "INSERT INTO symbols(id, name, kind, file_path, line_start, line_end) VALUES
                 (1, 'a', 'module', 'a.py', 1, 1),
                 (2, 'b', 'module', 'b.py', 1, 1),
                 (3, 'large', 'module', 'z.py', 1, 1);
             INSERT INTO edges(from_id, to_name, kind, line) VALUES
                 (1, 'b', 'imports', 1), (2, 'a', 'imports', 1),
                 (3, 'oversized', 'imports', 1);",
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end)
             VALUES ('oversized', 'module', ?1, 1, 1)",
                params!["x".repeat(DEPENDENCY_CYCLE_PATH_BYTES)],
            )
            .unwrap();
        assert_eq!(
            store
                .dependency_cycle_members(&["a.py".into(), "z.py".into()])
                .unwrap(),
            (vec![], true)
        );
        assert_eq!(
            store
                .dependency_cycle_members(&vec!["a.py".into(); DEPENDENCY_CYCLE_FILE_LIMIT + 1])
                .unwrap(),
            (vec![], true)
        );
        assert_eq!(
            store
                .dependency_cycle_members(&["x".repeat(DEPENDENCY_CYCLE_PATH_BYTES + 1)])
                .unwrap(),
            (vec![], true)
        );
    }

    #[test]
    fn dependency_cycle_members_report_budget_exhaustion_and_propagate_failures() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("cycles.db")).unwrap();
        let roots = ["a.py".into()];
        for budget in [
            WorkBudget {
                deadline: Some(Duration::ZERO),
                op_ticks: None,
            },
            WorkBudget {
                deadline: None,
                op_ticks: Some(0),
            },
        ] {
            store.set_default_work_budget(budget);
            assert_eq!(
                store.dependency_cycle_members(&roots).unwrap(),
                (vec![], true)
            );
            store.take_interrupt_source();
        }
        store.set_default_work_budget(WorkBudget::UNLIMITED);
        store
            .conn
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < 225)
             INSERT INTO symbols(id, name, kind, file_path, line_start, line_end)
             SELECT n, 'dense', 'module', 'dense/' || n, 1, 1 FROM ids;
             INSERT INTO edges(from_id, to_name, kind, line)
             SELECT id, 'dense', 'imports', 1 FROM symbols;",
            )
            .unwrap();
        store.set_default_work_budget(WorkBudget {
            deadline: None,
            op_ticks: Some(1),
        });
        assert_eq!(
            store.dependency_cycle_members(&["dense/1".into()]).unwrap(),
            (vec![], true)
        );
        assert_eq!(store.work_budget_depth(), 0);
        store.take_interrupt_source();
        store.set_default_work_budget(WorkBudget::UNLIMITED);
        store.cancel_handle().cancel();
        let error = store.dependency_cycle_members(&roots).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        assert_eq!(store.take_interrupt_source(), Some(InterruptSource::Cancel));
        store.conn.execute_batch("DROP TABLE edges").unwrap();
        assert!(store.dependency_cycle_members(&roots).is_err());
        assert_eq!(
            store.dependency_cycle_members(&[]).unwrap(),
            (vec![], false)
        );
    }

    #[test]
    fn dependency_cycles_end_to_end() {
        let path = tmp_db("dep_cycles");
        let store = Store::open(&path).unwrap();
        // a.py imports `bar` (in b.py); b.py imports `foo` (in a.py) → cycle a.py ↔ b.py.
        // c.py is acyclic (only imports `bar`).
        let a_mod = store
            .insert_symbol("<module>", "module", "a.py", 1, 100, None, None)
            .unwrap();
        let b_mod = store
            .insert_symbol("<module>", "module", "b.py", 1, 100, None, None)
            .unwrap();
        let c_mod = store
            .insert_symbol("<module>", "module", "c.py", 1, 100, None, None)
            .unwrap();
        store
            .insert_symbol("foo", "function", "a.py", 10, 20, None, None)
            .unwrap();
        store
            .insert_symbol("bar", "function", "b.py", 10, 20, None, None)
            .unwrap();

        store.insert_edge(a_mod, None, "bar", "imports", 1).unwrap();
        store.insert_edge(b_mod, None, "foo", "imports", 1).unwrap();
        store.insert_edge(c_mod, None, "bar", "imports", 1).unwrap();

        for min_size in [0, 1, 2] {
            let (cycles, truncated) = store.dependency_cycles(None, min_size).unwrap();
            assert!(!truncated);
            assert_eq!(cycles, [["a.py", "b.py"]], "min_size={min_size}");
        }

        let (bigger, bigger_truncated) = store.dependency_cycles(None, 3).unwrap();
        assert!(!bigger_truncated);
        assert!(bigger.is_empty());

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dependency_cycles_resolve_cpp_includes_to_header_files() {
        let path = tmp_db("dep_cycles_cpp_includes");
        let store = Store::open(&path).unwrap();
        let a_module = store
            .insert_symbol("<module>", "module", "src/a.h", 1, 10, None, None)
            .unwrap();
        let b_module = store
            .insert_symbol("<module>", "module", "src/b.h", 1, 10, None, None)
            .unwrap();
        store
            .insert_symbol("A", "class", "src/a.h", 2, 4, None, Some(a_module))
            .unwrap();
        store
            .insert_symbol("B", "class", "src/b.h", 2, 4, None, Some(b_module))
            .unwrap();
        store
            .conn
            .execute("UPDATE symbols SET language = 'cpp'", [])
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO edges(from_id, to_name, to_path, kind, line) VALUES (?1, 'b.h', 'b.h::*', 'imports', 1)",
                params![a_module],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO edges(from_id, to_name, to_path, kind, line) VALUES (?1, 'a.h', 'a.h::*', 'imports', 1)",
                params![b_module],
            )
            .unwrap();

        let (cycles, truncated) = store.dependency_cycles(Some("cpp"), 2).unwrap();
        assert!(!truncated);
        assert_eq!(
            cycles,
            vec![vec!["src/a.h".to_string(), "src/b.h".to_string()]]
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn centrality_filters_prefix_and_kind() {
        let path = tmp_db("centrality_filters");
        let store = Store::open(&path).unwrap();
        let api_fn = store
            .insert_symbol("api_target", "function", "src/api/x.py", 1, 5, None, None)
            .unwrap();
        let core_cls = store
            .insert_symbol("CoreClass", "class", "src/core/x.py", 1, 5, None, None)
            .unwrap();
        let caller = store
            .insert_symbol("c", "function", "src/api/y.py", 1, 5, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(api_fn), "api_target", "calls", 2)
            .unwrap();
        store
            .insert_edge(caller, Some(core_cls), "CoreClass", "calls", 3)
            .unwrap();

        // Prefix src/api/ excludes the class in src/core/.
        let api_only = store
            .centrality_bounded(Some("src/api/"), None, None, 10)
            .map(|(_, rows)| rows)
            .unwrap();
        let names: Vec<&str> = api_only.iter().map(|(s, _, _)| s.name.as_str()).collect();
        assert!(names.contains(&"api_target"));
        assert!(!names.contains(&"CoreClass"));

        // Kind filter: class only.
        let classes = store
            .centrality_bounded(None, None, Some("class"), 10)
            .map(|(_, rows)| rows)
            .unwrap();
        let class_names: Vec<&str> = classes.iter().map(|(s, _, _)| s.name.as_str()).collect();
        assert!(class_names.contains(&"CoreClass"));
        assert!(!class_names.contains(&"api_target"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn prefix_queries_treat_sql_wildcards_as_path_characters() {
        let path = tmp_db("literal_prefix_queries");
        let store = Store::open(&path).unwrap();
        for file in [
            "src/%dir/lib.rs",
            "src/xdir/caller.rs",
            "src/_dir/lib.rs",
            "src/ydir/caller.rs",
            "src/Case/lib.rs",
            "src/case/lib.rs",
        ] {
            store.upsert_file(file, 1, 1).unwrap();
        }

        let percent_target = store
            .insert_symbol(
                "percent_target",
                "function",
                "src/%dir/lib.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let underscore_target = store
            .insert_symbol(
                "underscore_target",
                "function",
                "src/_dir/lib.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let percent_caller = store
            .insert_symbol(
                "percent_caller",
                "function",
                "src/xdir/caller.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        let underscore_caller = store
            .insert_symbol(
                "underscore_caller",
                "function",
                "src/ydir/caller.rs",
                1,
                2,
                None,
                None,
            )
            .unwrap();
        store
            .insert_edge(
                percent_caller,
                Some(percent_target),
                "percent_target",
                "calls",
                1,
            )
            .unwrap();
        store
            .insert_edge(
                underscore_caller,
                Some(underscore_target),
                "underscore_target",
                "calls",
                1,
            )
            .unwrap();

        let files = |prefix| {
            store
                .files_under(Some(prefix), None)
                .unwrap()
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(files("src/%dir"), vec![String::from("src/%dir/lib.rs")]);
        assert_eq!(files("src/_dir"), vec![String::from("src/_dir/lib.rs")]);
        assert_eq!(files("src/Case"), vec![String::from("src/Case/lib.rs")]);

        let surface = |prefix| {
            store
                .api_surface(prefix, None)
                .unwrap()
                .into_iter()
                .map(|symbol| symbol.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(surface("src/%dir"), vec![String::from("percent_target")]);
        assert_eq!(surface("src/_dir"), vec![String::from("underscore_target")]);

        let central = |prefix| {
            store
                .centrality_bounded(Some(prefix), None, None, 10)
                .map(|(_, rows)| rows)
                .unwrap()
                .into_iter()
                .map(|(symbol, _, _)| symbol.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(central("src/%dir"), vec![String::from("percent_target")]);
        assert_eq!(central("src/_dir"), vec![String::from("underscore_target")]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_scoped_queries_treat_percent_and_underscore_literally() {
        let path = tmp_db("map_literal_scope");
        let store = Store::open(&path).unwrap();
        for file in [
            "src/%dir/a.rs",
            "src/%directory/b.rs",
            "src/_dir/c.rs",
            "src/xdir/d.rs",
            "src/%file.rs",
            "src/other.rs",
        ] {
            store.upsert_file(file, 1, 1).unwrap();
        }

        assert_eq!(
            store.map_paths("src/%dir", "directory", 10).unwrap(),
            vec!["src/%dir/a.rs"]
        );
        assert_eq!(
            store.map_paths("src/_dir", "directory", 10).unwrap(),
            vec!["src/_dir/c.rs"]
        );
        assert_eq!(
            store.map_paths("src/%file.rs", "file", 10).unwrap(),
            vec!["src/%file.rs"]
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn production_classification_is_shared_by_files_and_symbols() {
        let path = tmp_db("production_classification_shared");
        let store = Store::open(&path).unwrap();
        for file in [
            "src/live.py",
            "src/test_helpers/service.py",
            "src/tests/service.py",
            "src/service_test.py",
        ] {
            store.upsert_file(file, 1, 1).unwrap();
            store
                .insert_symbol("entry", "function", file, 1, 2, None, None)
                .unwrap();
        }

        let files = store.map_paths_filtered("", "root", 10, true).unwrap();
        let symbols = store
            .conn
            .prepare(
                "SELECT DISTINCT file_path FROM symbols WHERE production = 1 ORDER BY file_path",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<SqlResult<Vec<String>>>()
            .unwrap();
        assert_eq!(files, symbols);
        assert_eq!(files, vec!["src/live.py", "src/test_helpers/service.py"]);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn map_boundaries_are_deterministic_and_exact_external_scope() {
        let path = tmp_db("map_boundaries");
        let store = Store::open(&path).unwrap();
        let app_target = store
            .insert_symbol(
                "app_target",
                "function",
                "src/app/lib.rs",
                10,
                12,
                None,
                None,
            )
            .unwrap();
        let core_target = store
            .insert_symbol(
                "core_target",
                "function",
                "src/core/lib.rs",
                20,
                22,
                None,
                None,
            )
            .unwrap();
        let app_internal = store
            .insert_symbol(
                "app_internal",
                "function",
                "src/app/internal.rs",
                1,
                3,
                None,
                None,
            )
            .unwrap();
        let app_sibling = store
            .insert_symbol(
                "app_sibling",
                "function",
                "src/application/caller.rs",
                1,
                3,
                None,
                None,
            )
            .unwrap();
        let core_external = store
            .insert_symbol("core_external", "function", "src/main.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(app_internal, Some(app_target), "app_target", "calls", 2)
            .unwrap();
        store
            .insert_edge(app_sibling, Some(app_target), "app_target", "calls", 2)
            .unwrap();
        store
            .insert_edge(core_external, Some(core_target), "core_target", "calls", 2)
            .unwrap();

        let rows = store
            .map_boundaries_filtered(
                &[
                    MapBoundaryScope {
                        label: "src/app".into(),
                        path: "src/app".into(),
                        match_mode: MapBoundaryMatch::Recursive,
                    },
                    MapBoundaryScope {
                        label: "src/core".into(),
                        path: "src/core".into(),
                        match_mode: MapBoundaryMatch::Recursive,
                    },
                ],
                20,
                400,
                false,
            )
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].component, "src/app");
        assert_eq!(rows[0].symbol.name, "app_target");
        assert_eq!(rows[1].component, "src/core");
        assert_eq!(rows[1].symbol.name, "core_target");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_boundaries_do_not_scan_unrelated_call_edges() {
        let path = tmp_db("map_boundary_target_indexes");
        let store = Store::open(&path).unwrap();
        let target = store
            .insert_symbol("boundary", "function", "src/app/lib.rs", 1, 3, None, None)
            .unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(target), "boundary", "calls", 2)
            .unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for _ in 0..20_000 {
            store
                .insert_edge(caller, None, "unrelated", "calls", 3)
                .unwrap();
        }
        store.conn.execute_batch("COMMIT").unwrap();

        let components = [MapBoundaryScope {
            label: "src/app".into(),
            path: "src/app".into(),
            match_mode: MapBoundaryMatch::Recursive,
        }];
        let rows = store
            .with_work_budget(
                WorkBudget {
                    deadline: None,
                    op_ticks: Some(30),
                },
                || store.map_boundaries_filtered(&components, 10, 10, false),
            )
            .expect("boundary lookup must use target indexes");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol.name, "boundary");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_boundaries_deduplicate_scoped_names_before_edge_lookup() {
        let path = tmp_db("map_boundary_duplicate_names");
        let store = Store::open(&path).unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for index in 0..5_000 {
            store
                .insert_symbol(
                    "shared",
                    "function",
                    &format!("src/app/{index:05}.rs"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
        }
        store.conn.execute_batch("COMMIT").unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_edge(caller, None, "shared", "calls", 1)
            .unwrap();
        let components = [MapBoundaryScope {
            label: "src/app".into(),
            path: "src/app".into(),
            match_mode: MapBoundaryMatch::Recursive,
        }];

        let rows = store
            .with_work_budget(
                WorkBudget {
                    deadline: None,
                    op_ticks: Some(300),
                },
                || store.map_boundaries_filtered(&components, 5, 5, false),
            )
            .expect("duplicate definitions must share one boundary-name lookup");
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|row| row.symbol.name == "shared"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn map_queries_obey_probe_limits_and_name_tie_order() {
        let path = tmp_db("map_probe_limits");
        let store = Store::open(&path).unwrap();
        for file in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            store.upsert_file(file, 1, 1).unwrap();
        }
        assert_eq!(
            store.map_paths("src", "directory", 2).unwrap(),
            vec!["src/a.rs", "src/b.rs"]
        );

        let zed = store
            .insert_symbol("zed", "function", "src/a.rs", 10, 12, None, None)
            .unwrap();
        let alpha = store
            .insert_symbol("alpha", "function", "src/a.rs", 10, 12, None, None)
            .unwrap();
        let caller = store
            .insert_symbol("caller", "function", "other.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(zed), "zed", "calls", 2)
            .unwrap();
        store
            .insert_edge(caller, Some(alpha), "alpha", "calls", 3)
            .unwrap();

        let ranked = store
            .map_centrality_filtered("src", "directory", 1, false)
            .unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].symbol.name, "alpha");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_hotspots_rank_unambiguous_names_before_pooled_collisions() {
        let path = tmp_db("map_hotspot_collision_confidence");
        let store = Store::open(&path).unwrap();
        let unique = store
            .insert_symbol("unique", "function", "src/a.rs", 1, 2, None, None)
            .unwrap();
        let shared = store
            .insert_symbol("shared", "function", "src/b.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_symbol("shared", "function", "vendor/shared.rs", 1, 2, None, None)
            .unwrap();
        let first = store
            .insert_symbol("first", "function", "outside/a.rs", 1, 2, None, None)
            .unwrap();
        let second = store
            .insert_symbol("second", "function", "outside/b.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_edge(first, Some(unique), "unique", "calls", 1)
            .unwrap();
        store
            .insert_edge(first, Some(shared), "shared", "calls", 2)
            .unwrap();
        store
            .insert_edge(second, Some(shared), "shared", "calls", 2)
            .unwrap();

        let ranked = store
            .map_centrality_filtered("src", "directory", 1, false)
            .unwrap();
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].symbol.name, "unique");
        assert_eq!(ranked[0].name_collision, 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_centrality_collision_work_is_seeded_by_scoped_names() {
        let path = tmp_db("map_scoped_collision_work");
        let store = Store::open(&path).unwrap();
        let target = store
            .insert_symbol("shared", "function", "src/app/lib.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_symbol("shared", "function", "vendor/shared.rs", 1, 3, None, None)
            .unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(target), "shared", "calls", 2)
            .unwrap();
        for index in 0..2_000 {
            store
                .insert_symbol(
                    &format!("unrelated_{index:04}"),
                    "function",
                    &format!("vendor/f{index:04}.rs"),
                    1,
                    1,
                    None,
                    None,
                )
                .unwrap();
        }

        let rows = store
            .map_centrality_filtered("src/app", "directory", 10, false)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol.name, "shared");
        assert_eq!(rows[0].name_collision, 2);

        let mut stmt = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 WITH scoped_defs AS (
                     SELECT name
                     FROM symbols
                     WHERE kind != 'module'
                       AND substr(file_path, 1, length(?1) + 1) = ?1 || '/'
                 ),
                 scoped_names AS (
                     SELECT DISTINCT name FROM scoped_defs
                 )
                 SELECT n.name,
                        (
                            SELECT COUNT(*)
                            FROM symbols s INDEXED BY idx_symbols_name
                            WHERE s.kind != 'module' AND s.name = n.name
                        )
                 FROM scoped_names n",
            )
            .unwrap();
        let plan = stmt
            .query_map(params!["src/app"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<SqlResult<Vec<_>>>()
            .unwrap();
        assert!(plan
            .iter()
            .any(|detail| detail.contains("CORRELATED SCALAR SUBQUERY")));
        assert!(plan
            .iter()
            .any(|detail| detail.contains("idx_symbols_name")));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_centrality_does_not_scan_unrelated_call_edges() {
        let path = tmp_db("map_scoped_degree_work");
        let store = Store::open(&path).unwrap();
        let target = store
            .insert_symbol("needle", "function", "src/app/lib.rs", 1, 3, None, None)
            .unwrap();
        let caller = store
            .insert_symbol("caller", "function", "outside.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(caller, Some(target), "needle", "calls", 2)
            .unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for _ in 0..20_000 {
            store
                .insert_edge(caller, None, "unrelated", "calls", 3)
                .unwrap();
        }
        store.conn.execute_batch("COMMIT").unwrap();

        let rows = store
            .with_work_budget(
                WorkBudget {
                    deadline: None,
                    op_ticks: Some(200),
                },
                || store.map_centrality_filtered("src/app", "directory", 10, false),
            )
            .expect("scope-seeded degree lookup must stay inside the work cap");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol.name, "needle");
        assert_eq!(rows[0].in_degree, 1);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn map_store_ordering_never_uses_database_id_as_observable_tiebreak() {
        type SymbolOrder = Vec<(String, Option<String>)>;

        fn snapshot(path: &Path, reverse: bool) -> (SymbolOrder, SymbolOrder) {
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

            let boundaries = store
                .map_boundaries_filtered(
                    &[MapBoundaryScope {
                        label: ".".into(),
                        path: "src".into(),
                        match_mode: MapBoundaryMatch::Direct,
                    }],
                    21,
                    401,
                    false,
                )
                .unwrap()
                .into_iter()
                .map(|row| (row.symbol.kind, row.symbol.signature))
                .collect();
            let centrality = store
                .map_centrality_filtered("src", "directory", 10, false)
                .unwrap()
                .into_iter()
                .map(|row| (row.symbol.kind, row.symbol.signature))
                .collect();
            (boundaries, centrality)
        }

        let first_path = tmp_db("map_store_semantic_order_first");
        let second_path = tmp_db("map_store_semantic_order_second");
        let first = snapshot(&first_path, false);
        let second_before = snapshot(&second_path, true);
        assert_eq!(first, second_before);
        assert_eq!(
            first.0,
            vec![
                ("function".into(), Some("fn tied()".into())),
                ("method".into(), Some("fn tied(&self)".into())),
            ]
        );
        Store::open(&second_path)
            .unwrap()
            .conn
            .execute_batch("VACUUM")
            .unwrap();
        let second_after = {
            let store = Store::open(&second_path).unwrap();
            let boundaries = store
                .map_boundaries_filtered(
                    &[MapBoundaryScope {
                        label: ".".into(),
                        path: "src".into(),
                        match_mode: MapBoundaryMatch::Direct,
                    }],
                    21,
                    401,
                    false,
                )
                .unwrap()
                .into_iter()
                .map(|row| (row.symbol.kind, row.symbol.signature))
                .collect::<Vec<_>>();
            let centrality = store
                .map_centrality_filtered("src", "directory", 10, false)
                .unwrap()
                .into_iter()
                .map(|row| (row.symbol.kind, row.symbol.signature))
                .collect::<Vec<_>>();
            (boundaries, centrality)
        };
        assert_eq!(first, second_after);
        std::fs::remove_file(&first_path).ok();
        std::fs::remove_file(&second_path).ok();
    }

    #[test]
    fn map_import_edges_are_scoped_before_fetch() {
        let path = tmp_db("map_import_edges");
        let store = Store::open(&path).unwrap();
        let inside_source = store
            .insert_symbol("<module>", "module", "src/app/a.rs", 1, 20, None, None)
            .unwrap();
        let outside_source = store
            .insert_symbol("<module>", "module", "src/other.rs", 1, 20, None, None)
            .unwrap();
        store
            .insert_symbol("target", "function", "src/app/b.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_symbol("target", "function", "src/outside/b.rs", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(inside_source, None, "target", "imports", 2)
            .unwrap();
        store
            .insert_edge(outside_source, None, "target", "imports", 2)
            .unwrap();

        assert_eq!(
            store.map_import_edges("src/app", "directory", 1).unwrap(),
            vec![("src/app/a.rs".into(), "src/app/b.rs".into())]
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_of_many_preserves_seed_evidence_and_minimum_depth() {
        let path = tmp_db("impact_many_evidence");
        let store = Store::open(&path).unwrap();
        let direct = store
            .insert_symbol("direct", "function", "src/direct.rs", 1, 2, None, None)
            .unwrap();
        let converged = store
            .insert_symbol("converged", "function", "tests/test.rs", 3, 4, None, None)
            .unwrap();
        store
            .insert_edge(direct, None, "alpha", "calls", 1)
            .unwrap();
        store.insert_edge(direct, None, "beta", "calls", 1).unwrap();
        store
            .insert_edge(converged, None, "direct", "calls", 3)
            .unwrap();

        let names = ["beta".to_string(), "alpha".to_string(), "beta".to_string()];
        let (total, rows) = store.impact_of_many_bounded(&names, 3, 5001, None).unwrap();
        assert_eq!(total, 4);
        assert_eq!(rows.len(), 4);
        assert!(rows
            .iter()
            .any(|row| { row.seed == "alpha" && row.symbol.name == "direct" && row.depth == 1 }));
        assert!(rows
            .iter()
            .any(|row| { row.seed == "beta" && row.symbol.name == "converged" && row.depth == 2 }));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_of_many_enforces_seed_and_row_limits() {
        let path = tmp_db("impact_many_limits");
        let store = Store::open(&path).unwrap();
        assert!(store
            .impact_of_many_bounded(&[], 1, 1, None)
            .map(|(_, rows)| rows)
            .is_err());
        assert!(store
            .impact_of_many_bounded(&vec!["seed".to_string(); 201], 1, 1, None)
            .map(|(_, rows)| rows)
            .is_err());
        assert!(store
            .impact_of_many_bounded(&["seed".to_string()], 0, 1, None)
            .map(|(_, rows)| rows)
            .is_err());
        assert!(store
            .impact_of_many_bounded(&["seed".to_string()], 11, 1, None)
            .map(|(_, rows)| rows)
            .is_err());
        assert!(store
            .impact_of_many_bounded(&["seed".to_string()], 1, 5002, None)
            .map(|(_, rows)| rows)
            .is_err());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_of_many_accepts_widened_depth_up_to_ten() {
        let path = tmp_db("impact_many_depth_ten");
        let store = Store::open(&path).unwrap();
        store
            .insert_symbol("seed", "function", "src/a.rs", 1, 2, None, None)
            .unwrap();
        // max_depth=10 must be accepted — it is the `mmcg_impact` tool's
        // advertised cap.
        assert!(store
            .impact_of_many_bounded(&["seed".to_string()], 10, 5001, None)
            .map(|(_, rows)| rows)
            .is_ok());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_of_many_collapses_repeated_edges_and_converging_cycles() {
        let path = tmp_db("impact_diamond");
        let store = Store::open(&path).unwrap();
        for (i, (name, calls)) in [
            ("left", ["alpha", "shared"]),
            ("right", ["alpha", "beta"]),
            ("shared", ["left", "right"]),
            ("leaf", ["shared", "beta"]),
        ]
        .iter()
        .enumerate()
        {
            let line = i as u32 + 1;
            let id = store
                .insert_symbol(name, "function", "x.py", line, line, None, None)
                .unwrap();
            for call in calls {
                for site in 1..=16 {
                    store.insert_edge(id, None, call, "calls", site).unwrap();
                }
            }
        }
        let _budget = override_impact_precision_budget(WorkBudget {
            deadline: None,
            op_ticks: Some(200),
        });
        let (total, rows) = store
            .impact_of_many_bounded(&["alpha".into(), "beta".into()], 5, 5001, None)
            .unwrap();
        assert_eq!(total, 8);
        let depths: BTreeMap<_, _> = rows
            .iter()
            .map(|r| ((r.seed.as_str(), r.symbol.name.as_str()), r.depth))
            .collect();
        assert_eq!(depths.len(), 8);
        assert_eq!(depths[&("alpha", "leaf")], 3);
        assert_eq!(depths[&("beta", "leaf")], 1);
        assert_eq!(depths[&("beta", "left")], 3);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn impact_of_many_aborts_dense_collision_cycle_work() {
        let path = tmp_db("impact_many_dense_cycle");
        let store = Store::open(&path).unwrap();
        for index in 0..80 {
            let name = format!("node{}", index % 8);
            let id = store
                .insert_symbol(
                    &name,
                    "function",
                    &format!("src/{index}.rs"),
                    1,
                    2,
                    None,
                    None,
                )
                .unwrap();
            for target in 0..8 {
                store
                    .insert_edge(id, None, &format!("node{target}"), "calls", 1)
                    .unwrap();
            }
        }
        let result = store
            .impact_of_many_bounded(&["node0".to_string()], 5, 5001, None)
            .map(|(_, rows)| rows);
        assert!(result.is_err() || result.as_ref().is_ok_and(|rows| rows.len() <= 5001));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn impact_of_many_uses_target_indexes_for_a_unique_seed() {
        let path = tmp_db("impact_many_unique_seed_index");
        let store = Store::open(&path).unwrap();
        let caller = store
            .insert_symbol("caller", "function", "src/caller.rs", 1, 2, None, None)
            .unwrap();
        store
            .insert_edge(caller, None, "needle", "calls", 1)
            .unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for _ in 0..20_000 {
            store
                .insert_edge(caller, None, "unrelated", "calls", 2)
                .unwrap();
        }
        store.conn.execute_batch("COMMIT").unwrap();

        let rows = store
            .with_work_budget(
                WorkBudget {
                    deadline: None,
                    op_ticks: Some(50),
                },
                || {
                    store
                        .impact_of_many_bounded(&["needle".to_string()], 1, 10, None)
                        .map(|(_, rows)| rows)
                },
            )
            .expect("unique target lookup must not scan every call edge");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].symbol.name, "caller");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn open_sets_busy_timeout_and_cache_size() {
        let path = tmp_db("pragmas");
        let store = Store::open(&path).unwrap();
        let busy_timeout: i64 = store
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);
        let cache_size: i64 = store
            .conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cache_size, -65536);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn default_budgets_match_documented_contract() {
        // Default budget for MCP serve: 10,000ms; CLI queries: 60,000ms;
        // 0 = unlimited (both contexts share the same env var, only the
        // fallback default differs).
        assert_eq!(DEFAULT_SERVE_BUDGET_MS, 10_000);
        assert_eq!(DEFAULT_CLI_BUDGET_MS, 60_000);
        assert!(WorkBudget::from_millis(0).deadline.is_none());
        assert_eq!(
            WorkBudget::from_millis(5).deadline,
            Some(Duration::from_millis(5))
        );
        let path = tmp_db("default_budget_wiring");
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.default_work_budget().deadline,
            Some(Duration::from_millis(DEFAULT_SERVE_BUDGET_MS))
        );
        std::fs::remove_file(&path).ok();
    }

    fn assert_sqlite_interrupted(result: &SqlResult<i64>) {
        assert!(
            matches!(
                result,
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if e.code == rusqlite::ErrorCode::OperationInterrupted
            ),
            "expected a work-budget interrupt, got {result:?}"
        );
    }

    #[test]
    fn work_budget_interrupts_sqlite_at_a_deterministic_op_cap() {
        let path = tmp_db("work_budget_op_cap");
        let store = Store::open(&path).unwrap();
        let result = store.run_interrupt_probe(WorkBudget {
            deadline: None,
            op_ticks: Some(1),
        });

        assert_sqlite_interrupted(&result);
        assert_eq!(store.take_interrupt_source(), Some(InterruptSource::Budget));
        assert_eq!(
            store.ops_counter.load(Ordering::Relaxed),
            1,
            "the first 1,000-instruction progress tick must raise the interrupt"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn fifty_millisecond_work_budget_interrupts_with_scheduler_tolerance() {
        const BUDGET: Duration = Duration::from_millis(50);
        const SCHEDULER_TOLERANCE: Duration = Duration::from_secs(1);

        let path = tmp_db("work_budget_deadline");
        let store = Store::open(&path).unwrap();
        let budget = WorkBudget::from_millis(BUDGET.as_millis() as u64);
        assert_eq!(budget.deadline, Some(BUDGET));
        assert_eq!(budget.op_ticks, None);

        let started = Instant::now();
        let result = store.run_interrupt_probe(budget);
        let elapsed = started.elapsed();

        // Correct SQLite interrupt propagation is proven without wall-clock
        // scheduling in the op-cap test above. This measurement independently
        // keeps the production 50ms deadline exact while allowing a descheduled
        // CI worker a bounded amount of wall-clock delay.
        assert_sqlite_interrupted(&result);
        assert_eq!(store.take_interrupt_source(), Some(InterruptSource::Budget));
        assert!(
            elapsed >= BUDGET,
            "the deadline fired earlier than its 50ms contract: {elapsed:?}"
        );
        assert!(
            elapsed < BUDGET + SCHEDULER_TOLERANCE,
            "50ms deadline exceeded the 1s scheduler allowance: {elapsed:?}"
        );
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn work_budget_nesting_takes_min() {
        let path = tmp_db("work_budget_nesting");
        let store = Store::open(&path).unwrap();

        // A budget composes with an already-installed parent via min — a
        // generous inner budget can never outlive a tighter outer one.
        let outer = WorkBudget {
            deadline: Some(Duration::from_millis(1)),
            op_ticks: None,
        };
        assert!(!store.push_work_budget(outer));
        std::thread::sleep(Duration::from_millis(5));
        let generous_inner = WorkBudget {
            deadline: Some(Duration::from_secs(5)),
            op_ticks: None,
        };
        assert!(
            store.push_work_budget(generous_inner),
            "inner budget must not extend past the already-expired outer one"
        );
        store.pop_work_budget();
        store.pop_work_budget();

        // Same for op ticks: an inner cap higher than the outer's *remaining*
        // ticks is clamped down, not honored at face value.
        let outer_ticks = WorkBudget {
            deadline: None,
            op_ticks: Some(10),
        };
        assert!(!store.push_work_budget(outer_ticks));
        store.ops_counter.fetch_add(10, Ordering::Relaxed);
        let generous_inner_ticks = WorkBudget {
            deadline: None,
            op_ticks: Some(1_000_000),
        };
        assert!(
            store.push_work_budget(generous_inner_ticks),
            "inner op-tick cap must be bounded by the outer's already-consumed ticks"
        );
        store.pop_work_budget();
        store.pop_work_budget();
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn local_precision_budget_clears_only_its_own_interrupt_marker() {
        fn long_query(store: &Store) -> SqlResult<i64> {
            store
                .conn
                .prepare(
                    "WITH RECURSIVE cnt(x) AS (
                         SELECT 1
                         UNION ALL
                         SELECT x + 1 FROM cnt WHERE x < 100000000
                     )
                     SELECT count(*) FROM cnt",
                )?
                .query_row([], |row| row.get(0))
        }

        let path = tmp_db("local_precision_budget_marker");
        let store = Store::open(&path).unwrap();

        assert!(!store.push_work_budget(WorkBudget {
            deadline: None,
            op_ticks: Some(1_000),
        }));
        let local = store.with_local_work_budget(
            WorkBudget {
                deadline: None,
                op_ticks: Some(1),
            },
            || long_query(&store),
        );
        assert_sqlite_interrupted(&local);
        assert_eq!(store.interrupt_source(), None);
        assert!(!store.work_interrupted());
        store.pop_work_budget();

        assert!(!store.push_work_budget(WorkBudget {
            deadline: None,
            op_ticks: Some(1),
        }));
        let inherited = store.with_local_work_budget(
            WorkBudget {
                deadline: None,
                op_ticks: Some(1_000),
            },
            || long_query(&store),
        );
        assert_sqlite_interrupted(&inherited);
        assert_eq!(store.interrupt_source(), Some(InterruptSource::Budget));
        store.pop_work_budget();
        assert_eq!(store.take_interrupt_source(), Some(InterruptSource::Budget));
        std::fs::remove_file(&path).ok();
    }

    struct XorShift64(u64);
    impl XorShift64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[derive(Clone)]
    struct GenSymbol {
        name: String,
        kind: String,
        file_path: String,
        line_start: u32,
        language: String,
    }

    #[derive(Clone)]
    struct GenEdge {
        from: usize,
        to_name: String,
        to_type: Option<String>,
    }

    const GEN_NAMES: &[&str] = &["Alpha", "Beta", "Gamma", "Delta"];
    const GEN_KINDS: &[&str] = &["function", "method", "class"];
    const GEN_FILES: &[&str] = &["src/a.rs", "src/sub/b.rs", "tests/t.rs"];
    const GEN_LANGUAGES: &[&str] = &["python", "rust"];

    /// Randomized calls-graph: few distinct names (forces same-name
    /// collisions across kinds), a mix of production and non-production
    /// files, a mix of languages, and edges that include `to_type`-only
    /// shapes (`Type::method()` — `to_name` resolves to no definition, only
    /// `to_type` matches a real name) — the case the degree pre-aggregation
    /// must union the `to_name` and `to_type` branches to get right.
    fn gen_calls_graph(
        seed: u64,
        symbol_count: usize,
        edge_count: usize,
    ) -> (Vec<GenSymbol>, Vec<GenEdge>) {
        let mut rng = XorShift64(seed.wrapping_mul(2).wrapping_add(1) | 1);
        let symbols: Vec<GenSymbol> = (0..symbol_count)
            .map(|index| GenSymbol {
                name: GEN_NAMES[rng.below(GEN_NAMES.len())].to_string(),
                kind: GEN_KINDS[rng.below(GEN_KINDS.len())].to_string(),
                file_path: GEN_FILES[rng.below(GEN_FILES.len())].to_string(),
                line_start: index as u32 + 1,
                language: GEN_LANGUAGES[rng.below(GEN_LANGUAGES.len())].to_string(),
            })
            .collect();
        let edges: Vec<GenEdge> = (0..edge_count)
            .map(|index| {
                let from = rng.below(symbol_count);
                match rng.below(3) {
                    0 => GenEdge {
                        from,
                        to_name: GEN_NAMES[rng.below(GEN_NAMES.len())].to_string(),
                        to_type: None,
                    },
                    1 => GenEdge {
                        from,
                        to_name: format!("__no_such_definition_{index}"),
                        to_type: Some(GEN_NAMES[rng.below(GEN_NAMES.len())].to_string()),
                    },
                    _ => GenEdge {
                        from,
                        to_name: GEN_NAMES[rng.below(GEN_NAMES.len())].to_string(),
                        to_type: Some(GEN_NAMES[rng.below(GEN_NAMES.len())].to_string()),
                    },
                }
            })
            .collect();
        (symbols, edges)
    }

    fn seed_calls_graph(store: &Store, symbols: &[GenSymbol], edges: &[GenEdge]) -> Vec<i64> {
        let ids: Vec<i64> = symbols
            .iter()
            .map(|s| {
                let id = store
                    .insert_symbol(
                        &s.name,
                        &s.kind,
                        &s.file_path,
                        s.line_start,
                        s.line_start + 1,
                        None,
                        None,
                    )
                    .unwrap();
                // `insert_symbol` doesn't take a `language` column — set it
                // directly so the equivalence tests can exercise the
                // `language` filter too.
                store
                    .conn
                    .execute(
                        "UPDATE symbols SET language = ?1 WHERE id = ?2",
                        params![s.language, id],
                    )
                    .unwrap();
                id
            })
            .collect();
        for edge in edges {
            store
                .insert_edge_with_type(
                    ids[edge.from],
                    &edge.to_name,
                    edge.to_type.as_deref(),
                    "calls",
                    1,
                )
                .unwrap();
        }
        ids
    }

    /// Mirrors `production_path_filter` in Rust.
    fn production_excluded(file_path: &str) -> bool {
        !is_production_path(file_path)
    }

    fn bruteforce_in_degree(
        symbols: &[GenSymbol],
        edges: &[GenEdge],
        name: &str,
        production_only: bool,
    ) -> u32 {
        edges
            .iter()
            .filter(|edge| edge.to_name == name || edge.to_type.as_deref() == Some(name))
            .filter(|edge| !production_only || !production_excluded(&symbols[edge.from].file_path))
            .map(|edge| edge.from)
            .collect::<BTreeSet<_>>()
            .len() as u32
    }

    fn bruteforce_name_collision(symbols: &[GenSymbol], name: &str, production_only: bool) -> u32 {
        symbols
            .iter()
            .filter(|s| s.name == name)
            .filter(|s| !production_only || !production_excluded(&s.file_path))
            .count() as u32
    }

    #[test]
    fn centrality_equivalence_property() {
        for seed in 0..12u64 {
            let path = tmp_db(&format!("centrality_equiv_{seed}"));
            let store = Store::open(&path).unwrap();
            let (symbols, edges) = gen_calls_graph(seed, 24, 40);
            seed_calls_graph(&store, &symbols, &edges);

            for production_only in [false, true] {
                // `centrality` (no production_only param — always the
                // whole index) is only compared at production_only=false.
                if !production_only {
                    let actual = store
                        .centrality_bounded(None, None, None, 1000)
                        .map(|(_, rows)| rows)
                        .unwrap();
                    let mut expected: Vec<(String, String, String, u32, u32, u32)> = symbols
                        .iter()
                        .filter(|s| s.kind != "module")
                        .map(|s| {
                            let in_degree = bruteforce_in_degree(&symbols, &edges, &s.name, false);
                            let collisions = bruteforce_name_collision(&symbols, &s.name, false);
                            (
                                s.name.clone(),
                                s.kind.clone(),
                                s.file_path.clone(),
                                s.line_start,
                                in_degree,
                                collisions,
                            )
                        })
                        .filter(|(_, _, _, _, in_degree, _)| *in_degree > 0)
                        .collect();
                    expected.sort_by(|a, b| {
                        b.4.cmp(&a.4)
                            .then_with(|| a.2.cmp(&b.2))
                            .then_with(|| a.3.cmp(&b.3))
                    });
                    let actual_tuples: Vec<_> = actual
                        .iter()
                        .map(|(s, in_degree, collisions)| {
                            (
                                s.name.clone(),
                                s.kind.clone(),
                                s.file_path.clone(),
                                s.line_start,
                                *in_degree,
                                *collisions,
                            )
                        })
                        .collect();
                    assert_eq!(actual_tuples, expected, "seed {seed} centrality");

                    // `language` filters the result symbols only — in-degree
                    // itself is computed across all edges regardless of the
                    // caller's language.
                    for language in GEN_LANGUAGES {
                        let actual = store
                            .centrality_bounded(None, Some(language), None, 1000)
                            .map(|(_, rows)| rows)
                            .unwrap();
                        let mut expected: Vec<(String, String, String, u32, u32, u32)> = symbols
                            .iter()
                            .filter(|s| s.kind != "module" && s.language == *language)
                            .map(|s| {
                                let in_degree =
                                    bruteforce_in_degree(&symbols, &edges, &s.name, false);
                                let collisions =
                                    bruteforce_name_collision(&symbols, &s.name, false);
                                (
                                    s.name.clone(),
                                    s.kind.clone(),
                                    s.file_path.clone(),
                                    s.line_start,
                                    in_degree,
                                    collisions,
                                )
                            })
                            .filter(|(_, _, _, _, in_degree, _)| *in_degree > 0)
                            .collect();
                        expected.sort_by(|a, b| {
                            b.4.cmp(&a.4)
                                .then_with(|| a.2.cmp(&b.2))
                                .then_with(|| a.3.cmp(&b.3))
                        });
                        let actual_tuples: Vec<_> = actual
                            .iter()
                            .map(|(s, in_degree, collisions)| {
                                (
                                    s.name.clone(),
                                    s.kind.clone(),
                                    s.file_path.clone(),
                                    s.line_start,
                                    *in_degree,
                                    *collisions,
                                )
                            })
                            .collect();
                        assert_eq!(
                            actual_tuples, expected,
                            "seed {seed} centrality language={language}"
                        );
                    }
                }

                // `map_centrality_filtered` at scope="root" (the whole
                // index) exercises the rewritten `name_degrees` CTE across
                // production_only on/off.
                let actual = store
                    .map_centrality_filtered(".", "root", 1000, production_only)
                    .unwrap();
                let mut expected: Vec<(String, String, String, u32, u32, u32)> = symbols
                    .iter()
                    .filter(|s| s.kind != "module")
                    .filter(|s| !production_only || !production_excluded(&s.file_path))
                    .map(|s| {
                        let in_degree =
                            bruteforce_in_degree(&symbols, &edges, &s.name, production_only);
                        let collisions =
                            bruteforce_name_collision(&symbols, &s.name, production_only);
                        (
                            s.name.clone(),
                            s.kind.clone(),
                            s.file_path.clone(),
                            s.line_start,
                            in_degree,
                            collisions,
                        )
                    })
                    .filter(|(_, _, _, _, in_degree, _)| *in_degree > 0)
                    .collect();
                expected.sort_by(|a, b| {
                    (a.5 > 1)
                        .cmp(&(b.5 > 1))
                        .then_with(|| b.4.cmp(&a.4))
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| a.3.cmp(&b.3))
                });
                let actual_tuples: Vec<_> = actual
                    .iter()
                    .map(|row| {
                        (
                            row.symbol.name.clone(),
                            row.symbol.kind.clone(),
                            row.symbol.file_path.clone(),
                            row.symbol.line_start,
                            row.in_degree,
                            row.name_collision,
                        )
                    })
                    .collect();
                assert_eq!(
                    actual_tuples, expected,
                    "seed {seed} map_centrality_filtered production_only={production_only}"
                );
            }
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn unreferenced_equivalence_property() {
        for seed in 0..12u64 {
            let path = tmp_db(&format!("unreferenced_equiv_{seed}"));
            let store = Store::open(&path).unwrap();
            let (symbols, edges) = gen_calls_graph(seed, 24, 30);
            seed_calls_graph(&store, &symbols, &edges);

            let referenced: BTreeSet<&str> = edges
                .iter()
                .flat_map(|edge| {
                    std::iter::once(edge.to_name.as_str()).chain(edge.to_type.as_deref())
                })
                .collect();
            for kind in [None, Some("function"), Some("method")] {
                for language in [None, Some("python"), Some("rust")] {
                    let actual = store.unreferenced(kind, language).unwrap();
                    let mut expected: Vec<(String, String, String, u32)> = symbols
                        .iter()
                        .filter(|s| s.kind != "module")
                        .filter(|s| kind.is_none_or(|k| s.kind == k))
                        .filter(|s| language.is_none_or(|l| s.language == l))
                        .filter(|s| !referenced.contains(s.name.as_str()))
                        .map(|s| {
                            (
                                s.name.clone(),
                                s.kind.clone(),
                                s.file_path.clone(),
                                s.line_start,
                            )
                        })
                        .collect();
                    expected.sort_by(|a, b| (&a.2, a.3).cmp(&(&b.2, b.3)));
                    let actual_tuples: Vec<_> = actual
                        .iter()
                        .map(|s| {
                            (
                                s.name.clone(),
                                s.kind.clone(),
                                s.file_path.clone(),
                                s.line_start,
                            )
                        })
                        .collect();
                    assert_eq!(
                        actual_tuples, expected,
                        "seed {seed} kind {kind:?} language {language:?}"
                    );
                }
            }
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn api_surface_equivalence_property() {
        for seed in 0..12u64 {
            let path = tmp_db(&format!("api_surface_equiv_{seed}"));
            let store = Store::open(&path).unwrap();
            let (symbols, edges) = gen_calls_graph(seed, 24, 40);
            seed_calls_graph(&store, &symbols, &edges);

            let prefix = "src/";
            let externally_referenced: BTreeSet<&str> = edges
                .iter()
                .filter(|edge| !symbols[edge.from].file_path.starts_with(prefix))
                .flat_map(|edge| {
                    std::iter::once(edge.to_name.as_str()).chain(edge.to_type.as_deref())
                })
                .collect();
            for language in [None, Some("python"), Some("rust")] {
                let actual = store.api_surface(prefix, language).unwrap();
                let expected: BTreeSet<(String, String, String, u32)> = symbols
                    .iter()
                    .filter(|s| s.kind != "module")
                    .filter(|s| s.file_path.starts_with(prefix))
                    .filter(|s| language.is_none_or(|l| s.language == l))
                    .filter(|s| externally_referenced.contains(s.name.as_str()))
                    .map(|s| {
                        (
                            s.name.clone(),
                            s.kind.clone(),
                            s.file_path.clone(),
                            s.line_start,
                        )
                    })
                    .collect();
                let actual_set: BTreeSet<(String, String, String, u32)> = actual
                    .iter()
                    .map(|s| {
                        (
                            s.name.clone(),
                            s.kind.clone(),
                            s.file_path.clone(),
                            s.line_start,
                        )
                    })
                    .collect();
                assert_eq!(actual_set, expected, "seed {seed} language {language:?}");
            }
            std::fs::remove_file(&path).ok();
        }
    }

    #[derive(Clone)]
    struct GenImportEdge {
        from_file: usize,
        to_name: String,
    }

    const GEN_IMPORT_FILES: &[&str] = &["src/a.py", "src/b.py", "src/c.py", "tests/t.py"];

    fn gen_import_graph(seed: u64, edge_count: usize) -> (Vec<GenSymbol>, Vec<GenImportEdge>) {
        let mut rng = XorShift64(seed.wrapping_mul(3).wrapping_add(1) | 1);
        // One `<module>` symbol per file plus a handful of real definitions,
        // several sharing a name across files (the collision case
        // `map_import_edges_filtered`'s pre-dedup must still resolve to the
        // same DISTINCT file pairs as the old per-edge join).
        let mut symbols = Vec::new();
        for (index, file) in GEN_IMPORT_FILES.iter().enumerate() {
            symbols.push(GenSymbol {
                name: "<module>".to_string(),
                kind: "module".to_string(),
                file_path: file.to_string(),
                line_start: (index as u32) * 100 + 1,
                language: "python".to_string(),
            });
        }
        for index in 0..8 {
            symbols.push(GenSymbol {
                name: GEN_NAMES[index % GEN_NAMES.len()].to_string(),
                kind: "function".to_string(),
                file_path: GEN_IMPORT_FILES[index % GEN_IMPORT_FILES.len()].to_string(),
                line_start: 1000 + index as u32,
                language: "python".to_string(),
            });
        }
        let edges: Vec<GenImportEdge> = (0..edge_count)
            .map(|_| GenImportEdge {
                from_file: rng.below(GEN_IMPORT_FILES.len()),
                to_name: GEN_NAMES[rng.below(GEN_NAMES.len())].to_string(),
            })
            .collect();
        (symbols, edges)
    }

    fn seed_import_graph(
        store: &Store,
        symbols: &[GenSymbol],
        edges: &[GenImportEdge],
    ) -> Vec<i64> {
        let ids: Vec<i64> = symbols
            .iter()
            .map(|s| {
                store
                    .insert_symbol(
                        &s.name,
                        &s.kind,
                        &s.file_path,
                        s.line_start,
                        s.line_start + 1,
                        None,
                        None,
                    )
                    .unwrap()
            })
            .collect();
        // Module symbols come first, one per `GEN_IMPORT_FILES` entry.
        for edge in edges {
            store
                .insert_edge(ids[edge.from_file], None, &edge.to_name, "imports", 1)
                .unwrap();
        }
        ids
    }

    #[test]
    fn import_edges_equivalence_property() {
        for seed in 0..12u64 {
            let path = tmp_db(&format!("import_edges_equiv_{seed}"));
            let store = Store::open(&path).unwrap();
            let (symbols, edges) = gen_import_graph(seed, 24);
            seed_import_graph(&store, &symbols, &edges);

            for production_only in [false, true] {
                let actual = store
                    .map_import_edges_filtered(".", "root", 10_000, production_only)
                    .unwrap();
                let mut expected: BTreeSet<(String, String)> = BTreeSet::new();
                for edge in &edges {
                    let from_file = GEN_IMPORT_FILES[edge.from_file];
                    for target in symbols.iter().filter(|s| s.name == edge.to_name) {
                        if from_file == target.file_path {
                            continue;
                        }
                        if production_only
                            && (production_excluded(from_file)
                                || production_excluded(&target.file_path))
                        {
                            continue;
                        }
                        expected.insert((from_file.to_string(), target.file_path.clone()));
                    }
                }
                let actual_set: BTreeSet<(String, String)> = actual.into_iter().collect();
                assert_eq!(
                    actual_set, expected,
                    "seed {seed} production_only={production_only}"
                );
            }
            std::fs::remove_file(&path).ok();
        }
    }

    fn bruteforce_dependency_pairs(
        symbols: &[GenSymbol],
        edges: &[GenImportEdge],
        language: impl Fn(&str) -> Option<&'static str>,
    ) -> BTreeSet<(String, String)> {
        let mut pairs = BTreeSet::new();
        for edge in edges {
            let from_file = GEN_IMPORT_FILES[edge.from_file];
            for target in symbols.iter().filter(|s| s.name == edge.to_name) {
                if from_file == target.file_path
                    || language(from_file) != language(&target.file_path)
                {
                    continue;
                }
                pairs.insert((from_file.to_string(), target.file_path.clone()));
            }
        }
        pairs
    }

    #[test]
    fn dependency_cycles_equivalence_and_cap() {
        for seed in 0..12u64 {
            let path = tmp_db(&format!("dep_cycles_equiv_{seed}"));
            let store = Store::open(&path).unwrap();
            let (symbols, edges) = gen_import_graph(seed, 24);
            seed_import_graph(&store, &symbols, &edges);
            store
                .conn
                .execute_batch(
                    "UPDATE symbols SET language = CASE file_path
                 WHEN 'src/a.py' THEN 'rust' WHEN 'src/b.py' THEN 'python' ELSE NULL END",
                )
                .unwrap();

            let (actual, truncated) = store.dependency_cycles(None, 2).unwrap();
            assert!(!truncated);
            let pairs = bruteforce_dependency_pairs(&symbols, &edges, |file| match file {
                "src/a.py" => Some("rust"),
                "src/b.py" => Some("python"),
                _ => None,
            });
            let mut adj: std::collections::BTreeMap<String, Vec<String>> = Default::default();
            for (from, to) in &pairs {
                adj.entry(from.clone()).or_default().push(to.clone());
            }
            let mut expected: Vec<Vec<String>> = tarjan_scc(&adj)
                .into_iter()
                .filter(|c| c.len() >= 2)
                .collect();
            expected.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            assert_eq!(actual, expected, "seed {seed}");
            let roots: Vec<String> = GEN_IMPORT_FILES.iter().map(|file| (*file).into()).collect();
            let members: BTreeSet<_> = expected.into_iter().flatten().collect();
            assert_eq!(
                store.dependency_cycle_members(&roots).unwrap(),
                (members.into_iter().collect(), false),
                "seed {seed} root membership"
            );
            std::fs::remove_file(&path).ok();
        }

        // Above the pair cap, the truncation marker fires and Tarjan is
        // never run — capping a graph algorithm's input can split or hide
        // real cycles, so this must never look like "just more available".
        let path = tmp_db("dep_cycles_cap");
        let store = Store::open(&path).unwrap();
        let sources = 200;
        let targets = 250;
        assert_eq!(sources * targets, DEPENDENCY_CYCLE_PAIR_LIMIT);
        for index in 0..targets {
            let file = format!("target_{index}.py");
            store
                .insert_symbol("Shared", "function", &file, 1, 2, None, None)
                .unwrap();
        }
        for index in 0..sources {
            let file = format!("src/mod_{index}.py");
            let module = store
                .insert_symbol("<module>", "module", &file, 1, 2, None, None)
                .unwrap();
            store
                .insert_edge(module, None, "Shared", "imports", 1)
                .unwrap();
        }
        assert_eq!(store.dependency_cycles(None, 2).unwrap(), (vec![], false));

        store
            .insert_symbol("Back", "function", "src/mod_0.py", 1, 2, None, None)
            .unwrap();
        let module = store
            .insert_symbol("<module>", "module", "target_0.py", 1, 2, None, None)
            .unwrap();
        store
            .insert_edge(module, None, "Back", "imports", 1)
            .unwrap();
        let (cycles, truncated) = store.dependency_cycles(None, 2).unwrap();
        assert!(truncated);
        assert!(cycles.is_empty());
        std::fs::remove_file(&path).ok();
    }

    fn concept_signature_terms_for(path: &str, signature: &str) -> Vec<String> {
        concept_document("fixture", path, Some(signature), "")
            .signature_search
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    fn concept_signature_terms(signature: &str) -> Vec<String> {
        concept_signature_terms_for("src/fixture.rs", signature)
    }

    #[test]
    fn concept_normalization_splits_digits_identifiers_and_unicode_lowercase() {
        let terms =
            concept_index_terms("sha256Digest HTTP2Server OAuth2Client path/to_file-name").unwrap();
        for expected in [
            "sha256digest",
            "sha",
            "256",
            "digest",
            "http2server",
            "http",
            "2",
            "server",
            "oauth2client",
            "auth",
            "client",
            "tofilename",
            "to",
            "file",
            "name",
        ] {
            assert!(
                terms.iter().any(|term| term == expected),
                "missing {expected:?}"
            );
        }

        // `İ` (U+0130) lowercases to `i` + U+0307 (combining dot above). The
        // combining mark is not alphanumeric, so the producer drops it to stay
        // within the concept-term contract. Keeping it produced a term the
        // commit-time validator rejected, failing the whole file and leaving the
        // index stale.
        let expanded = concept_index_terms("İValue").unwrap();
        assert!(expanded.iter().any(|term| term == "ivalue"));
        assert!(expanded.iter().any(|term| term == "i"));
        assert!(expanded.iter().any(|term| term == "value"));
        assert!(!expanded.iter().any(|term| term.contains('\u{307}')));

        assert_eq!(
            concept_terms("parse_JUnit").unwrap(),
            ["parsejunit", "parse", "j", "unit"]
        );
        assert!(concept_index_terms("parse_JUnit read_TraceSpan")
            .unwrap()
            .contains(&"junit".to_string()));
        assert!(concept_index_terms("parse_JUnit read_TraceSpan")
            .unwrap()
            .contains(&"tracespan".to_string()));
    }

    #[test]
    fn normalized_documentation_from_case_folding_marks_passes_commit_validation() {
        // Lowercasing İ produces two code points. Commit validation must accept
        // terms produced by the same normalizer that feeds search.
        for source in [
            "İstanbul words list",
            "GÜI İÇİN başlık",
            "İ",
            "prefix İŞLEM suffix",
        ] {
            let normalized = normalize_concept_documentation(source)
                .unwrap_or_else(|| panic!("normalized {source:?}"));
            assert!(
                valid_documentation_search(&normalized.value),
                "rejected {:?} from {source:?}",
                normalized.value
            );
            assert!(
                !normalized.value.contains('\u{307}'),
                "combining mark survived in {:?}",
                normalized.value
            );
        }
    }

    #[test]
    fn python_decorator_redaction_keeps_types_after_division_and_strings() {
        let commented = concept_signature_terms_for(
            "src/fixture.py",
            "@label('TOPSECRET') # TOPSECRET\ndef candidate(value: ImportantType) -> ResultType",
        );
        assert!(commented.iter().any(|term| term == "importanttype"));
        assert!(commented.iter().any(|term| term == "resulttype"));
        assert!(!commented.iter().any(|term| term.contains("topsecret")));
        for decorator in [
            "@repeat(8 // 2)",
            "@label('TOPSECRET,other')",
            r#"@label(r"before\"TOPSECRET")"#,
            "@label(value='TOPSECRET,other')",
            r#"@label(value=r"before\"TOPSECRET")"#,
            "@repeat(value=8 // 2)",
            "@repeat(8 // 2,\n # TOPSECRET\n other=4)",
        ] {
            let signature =
                format!("{decorator} def candidate(value: ImportantType) -> ResultType");
            let terms = concept_signature_terms_for("src/fixture.py", &signature);
            for expected in ["importanttype", "resulttype"] {
                assert!(
                    terms.iter().any(|term| term == expected),
                    "{signature:?}: {terms:?}"
                );
            }
            assert!(
                !terms.iter().any(|term| term.contains("topsecret")),
                "{signature:?}: {terms:?}"
            );
        }
    }

    #[test]
    fn concept_signature_redaction_omits_comments_literals_templates_and_regexes() {
        let multiline = concept_signature_terms(
            "fn borrow<'a>(\n\t/* TOPSECRET */ x: &'a str,\n y: ImportantType, c: char = 'X'\n) -> &'a str",
        );
        for expected in ["borrow", "a", "str", "importanttype"] {
            assert!(
                multiline.iter().any(|term| term == expected),
                "missing {expected:?}"
            );
        }
        assert!(!multiline.iter().any(|term| term.contains("topsecret")));

        let python_comment = concept_signature_terms_for(
            "src/fixture.py",
            "def borrow(x: str, # OTHERSECRET\n y: ImportantType): ...",
        );
        assert!(python_comment.iter().any(|term| term == "importanttype"));
        assert!(!python_comment
            .iter()
            .any(|term| term.contains("othersecret")));

        let rust_attributes = concept_signature_terms_for(
            "src/fixture.rs",
            "#[inline] pub fn r#match<'a>(x: &'a str) -> &'a str",
        );
        for expected in ["inline", "match", "a", "str"] {
            assert!(
                rust_attributes.iter().any(|term| term == expected),
                "missing {expected:?}: {rust_attributes:?}"
            );
        }

        for signature in [
            "function f(x = `prefix,TOPSECRET`, y: ImportantType) {}",
            "function f(x = /a,b/, y: ImportantType) {}",
            "function f(x = /[/,]TOPSECRET/u, y: ImportantType) {}",
            r"function f(x = /a\/,TOPSECRET/u, y: ImportantType) {}",
            "function f(x = a < b, y: ImportantType) {}",
            "function f(x = value < limit, y: ImportantType) {}",
            "function f(x = value <= limit, y: ImportantType) {}",
            "function f(x = low < value && value < high, y: ImportantType) {}",
            "void f(int x = 1 << 2, ImportantType y={})",
            "function f(x = new Map<Key,Value>(), y: ImportantType) {}",
            "function f(x = amount / /prefix,TOPSECRET/.test(v), y: ImportantType) {}",
            "function f(x = `value ${a / b}`, y: ImportantType) {}",
            "function f(x = `value ${/TOPSECRET/.test(v)}`, y: ImportantType) {}",
            "function f(x = `${typeof /[}]`PREFIX,TOPSECRET/}`, y: ImportantType) {}",
        ] {
            let terms = concept_signature_terms_for("src/fixture.ts", signature);
            assert!(
                terms.iter().any(|term| term == "importanttype"),
                "following declaration token lost for {signature:?}: {terms:?}"
            );
            assert!(
                !terms.iter().any(|term| term.contains("topsecret")),
                "literal leaked for {signature:?}: {terms:?}"
            );
        }

        for hash_count in [0usize, 1, 16, 17, 255] {
            let hashes = "#".repeat(hash_count);
            let content = if hash_count == 0 {
                "TOPSECRET"
            } else {
                "inside \",TOPSECRET"
            };
            let signature = format!(
                "fn borrow<'a>(x: &'a str = r{hashes}\"{content}\"{hashes}, y: ImportantType)"
            );
            let terms = concept_signature_terms(&signature);
            assert!(terms.iter().any(|term| term == "importanttype"));
            assert!(!terms.iter().any(|term| term.contains("topsecret")));
            assert!(terms.iter().any(|term| term == "a"));
        }
        let c_raw =
            concept_signature_terms("fn f(x: str = cr#\"inside \",TOPSECRET\"#, y: ImportantType)");
        assert!(c_raw.iter().any(|term| term == "importanttype"));
        assert!(!c_raw.iter().any(|term| term.contains("topsecret")));

        for prefix in ["R", "u8R", "uR", "UR", "LR"] {
            let signature = format!(
                "void f(const char* x = {prefix}\"tag(before\",TOPSECRET)tag\", ImportantType y={{}})"
            );
            let terms = concept_signature_terms_for("src/fixture.cpp", &signature);
            assert!(
                terms.iter().any(|term| term == "importanttype"),
                "following declaration token lost for {signature:?}: {terms:?}"
            );
            assert!(
                !terms.iter().any(|term| term.contains("topsecret")),
                "raw literal leaked for {signature:?}: {terms:?}"
            );
        }

        for (path, signature, retained) in [
            (
                "src/fixture.ts",
                "function f(x = `outer ${`inner,TOPSECRET`}`, y: ImportantType) {}",
                "importanttype",
            ),
            (
                "src/fixture.cs",
                r#"[Label(""""prefix """ TOPSECRET"""")] public void F()"#,
                "void",
            ),
            (
                "src/fixture.ts",
                "@Matches(/TOPSECRET/) class Candidate {}",
                "candidate",
            ),
            (
                "src/fixture.py",
                "def f(cb=lambda a, TOPSECRET: a, y: ImportantType): ...",
                "importanttype",
            ),
            (
                "src/fixture.cs",
                r#"[Label($"{ "TOPSECRET" }")] public void Interpolated()"#,
                "interpolated",
            ),
            (
                "src/fixture.cs",
                r#"[Label($@"{ "TOPSECRET" }")] public void VerbatimInterpolated()"#,
                "verbatiminterpolated",
            ),
            (
                "src/fixture.py",
                "@label(f\"{ \"TOPSECRET\" }\")\ndef decorated() -> ImportantType: ...",
                "importanttype",
            ),
            (
                "src/fixture.rs",
                "fn f(/* outer /* inner */ TOPSECRET */ x: ImportantType)",
                "importanttype",
            ),
            (
                "src/fixture.cpp",
                "void f(auto x = Foo<1, TOPSECRET>{}, ImportantType y={})",
                "importanttype",
            ),
            (
                "src/fixture.ts",
                "function f(x = Foo<\"x\", TOPSECRET>(), y: ImportantType) {}",
                "importanttype",
            ),
        ] {
            let terms = concept_signature_terms_for(path, signature);
            assert!(
                terms.iter().any(|term| term == retained),
                "following declaration token lost for {signature:?}: {terms:?}"
            );
            assert!(
                !terms.iter().any(|term| term.contains("topsecret")),
                "literal/default leaked for {signature:?}: {terms:?}"
            );
        }

        for signature in [
            "Widget& operator=(const Widget& other)",
            "Widget& operator+=(const Widget& other)",
        ] {
            let terms = concept_signature_terms_for("src/fixture.cpp", signature);
            assert!(terms.iter().any(|term| term == "operator"));
            assert!(terms.iter().any(|term| term == "widget"));
            assert!(terms.iter().any(|term| term == "other"));
        }

        for path in ["src/fixture.mjs", "src/fixture.cjs"] {
            let terms = concept_signature_terms_for(
                path,
                "function f(x = /prefix,TOPSECRET/, y: ImportantType) {}",
            );
            assert!(terms.iter().any(|term| term == "importanttype"));
            assert!(!terms.iter().any(|term| term.contains("topsecret")));
        }
        let phtml = concept_signature_terms_for(
            "src/fixture.phtml",
            "function f($x, # TOPSECRET\n ImportantType $y)",
        );
        assert!(phtml.iter().any(|term| term == "importanttype"));
        assert!(!phtml.iter().any(|term| term.contains("topsecret")));
        for path in ["src/fixture.ipp", "src/fixture.tpp"] {
            let terms =
                concept_signature_terms_for(path, "Widget& operator+=(const Widget& other)");
            assert!(terms.iter().any(|term| term == "operator"));
            assert!(terms.iter().any(|term| term == "other"));
        }

        for signature in [
            "function f($x = <<<LABEL\nprefix,TOPSECRET\n    LABEL,\n ImportantType $y = null) {}",
            "function f($x = <<<'LABEL'\nprefix,TOPSECRET\nLABEL;\n, ImportantType $y = null) {}",
        ] {
            let terms = concept_signature_terms_for("src/fixture.php", signature);
            assert!(
                terms.iter().any(|term| term == "importanttype"),
                "following declaration token lost for heredoc {terms:?}"
            );
            assert!(
                !terms.iter().any(|term| term.contains("topsecret")),
                "heredoc leaked into corpus: {terms:?}"
            );
        }
    }

    #[test]
    fn concept_persisted_corpus_never_contains_signature_canaries() {
        let path = tmp_db("concept_signature_canaries");
        let store = Store::open(&path).unwrap();
        for (index, (source_path, signature)) in [
            (
                "src/template.ts",
                "function template(x = `outer ${`inner,TOPSECRET`}`, y: ImportantType) {}",
            ),
            (
                "src/raw.cs",
                r#"[Label(""""prefix """ TOPSECRET"""")] public void RawCandidate()"#,
            ),
            (
                "src/decorator.ts",
                "@Matches(/TOPSECRET/) class RegexCandidate {}",
            ),
            (
                "src/lambda.py",
                "def lambda_candidate(cb=lambda a, TOPSECRET: a, y: ImportantType): ...",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            store
                .insert_symbol(
                    &format!("candidate_{index}"),
                    "function",
                    source_path,
                    1,
                    1,
                    Some(signature),
                    None,
                )
                .unwrap();
        }
        store.finalize_index_contracts_current().unwrap();

        assert!(store
            .search_concepts("\"topsecret\"", 50)
            .unwrap()
            .is_empty());
        let documents = store
            .conn
            .prepare("SELECT signature_search FROM symbol_concepts ORDER BY symbol_id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<SqlResult<Vec<_>>>()
            .unwrap();
        assert_eq!(documents.len(), 4);
        assert!(documents
            .iter()
            .all(|document| !document.to_ascii_lowercase().contains("topsecret")));
        assert!(!store
            .search_concepts("\"importanttype\"", 50)
            .unwrap()
            .is_empty());
        assert!(!store
            .search_concepts("\"candidate\"", 50)
            .unwrap()
            .is_empty());

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_partial_can_find_generic_names_through_owned_documentation() {
        let store = Store::open_ephemeral().unwrap();
        let id = store
            .insert_symbol("audit", "function", "src/lib.rs", 1, 1, None, None)
            .unwrap();
        store.conn.execute(
            "UPDATE symbol_concepts SET documentation_search = 'amber birch cedar' WHERE symbol_id = ?1",
            [id],
        ).unwrap();
        store.finalize_index_contracts_current().unwrap();
        let terms = ["amber", "birch", "cedar", "quartz"].map(str::to_string);
        let (total, hits) = store
            .search_concepts_partial_bounded(&terms, 0b1111, 2, 2, 1, false)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "audit");
        assert_eq!(hits[0].matched_term_mask, 0b0111);
    }

    #[test]
    fn concept_test_scopes_stay_bounded_with_many_inline_modules() {
        let store = Store::open_ephemeral().unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for line in 1..=512 {
            let module = store
                .insert_symbol(
                    "scope",
                    "mod",
                    "src/lib.rs",
                    line,
                    line,
                    Some("#[cfg(test)] mod scope"),
                    None,
                )
                .unwrap();
            let helper = store
                .insert_symbol(
                    "needle",
                    "function",
                    "src/lib.rs",
                    line,
                    line,
                    None,
                    Some(module),
                )
                .unwrap();
            let runtime = store
                .insert_symbol("needle", "function", "src/lib.rs", line, line, None, None)
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE symbols SET language = 'rust' WHERE id IN (?1, ?2, ?3)",
                    params![module, helper, runtime],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE symbols SET decorators = ',cfg,' WHERE id = ?1",
                    [module],
                )
                .unwrap();
        }
        store.conn.execute_batch("COMMIT").unwrap();
        store.finalize_index_contracts_current().unwrap();
        let (total, hits) = store
            .with_work_budget(
                WorkBudget {
                    deadline: None,
                    op_ticks: Some(500),
                },
                || store.search_concepts_bounded("\"needle\"", 1, false),
            )
            .expect("test scopes must not rescan a language for each parent");
        assert_eq!(total, 512);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn concept_empty_partial_result_completes_within_a_bounded_vm_allowance() {
        let store = Store::open_ephemeral().unwrap();
        for line in 1..=4096 {
            store
                .insert_symbol("common", "function", "src/lib.rs", line, line, None, None)
                .unwrap();
        }
        store.finalize_index_contracts_current().unwrap();
        // One frequent word is insufficient evidence. Re-ranking its broad
        // posting list after finding no qualified rows exhausts this allowance.
        assert!(!store.push_work_budget(WorkBudget {
            deadline: None,
            op_ticks: Some(200),
        }));
        let result = store.search_concepts_partial_bounded(
            &[
                "common".to_string(),
                "absent".to_string(),
                "missing".to_string(),
            ],
            0b111,
            2,
            2,
            10,
            false,
        );
        let interrupted = store.take_interrupt_source();
        store.pop_work_budget();
        let (total, hits) = result.expect("empty partial results must fit the VM allowance");
        assert_eq!(total, 0);
        assert!(hits.is_empty());
        assert_eq!(interrupted, None);
    }

    #[test]
    fn concept_insert_symbol_savepoint_nests_and_rolls_back_both_rows() {
        let path = tmp_db("concept_nested_savepoint");
        let store = Store::open(&path).unwrap();
        store
            .insert_symbol(
                "firstHandler",
                "function",
                "src/first.rs",
                1,
                2,
                Some("fn first_handler()"),
                None,
            )
            .unwrap();
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());
        assert_eq!(store.symbol_count().unwrap(), 1);
        assert_eq!(store.concept_count().unwrap(), 1);

        store.conn.execute_batch("BEGIN").unwrap();
        store
            .insert_symbol(
                "secondHandler",
                "function",
                "src/second.rs",
                1,
                2,
                Some("fn second_handler()"),
                None,
            )
            .unwrap();
        assert_eq!(store.symbol_count().unwrap(), 2);
        assert_eq!(store.concept_count().unwrap(), 2);
        store.conn.execute_batch("ROLLBACK").unwrap();

        assert_eq!(store.symbol_count().unwrap(), 1);
        assert_eq!(store.concept_count().unwrap(), 1);
        assert!(store.concept_contract_current().unwrap());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_old_writer_dirty_marker_blocks_incomplete_finalization() {
        let path = tmp_db("concept_old_writer_dirty");
        let store = Store::open(&path).unwrap();
        store
            .insert_symbol("ready", "function", "src/ready.rs", 1, 2, None, None)
            .unwrap();
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());

        store
            .conn
            .execute(
                "INSERT INTO symbols(name, kind, file_path, line_start, line_end)
                 VALUES ('legacy_only', 'function', 'src/legacy.rs', 1, 2)",
                [],
            )
            .unwrap();
        assert!(!store.concept_contract_current().unwrap());
        assert!(store.finalize_index_contracts_current().is_err());
        assert!(!store.concept_contract_current().unwrap());

        store
            .conn
            .execute("DELETE FROM symbols WHERE name = 'legacy_only'", [])
            .unwrap();
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_documentation_legacy_file_writer_cannot_finalize_current() {
        let path = tmp_db("concept_documentation_legacy_file_writer");
        let mut store = Store::open(&path).unwrap();
        store
            .commit_file(PendingFile {
                path: "src/legacy.rs".to_string(),
                mtime: 1,
                content_sha256: "legacy-hash".to_string(),
                language: "rust".to_string(),
                symbols: vec![PendingSymbol {
                    name: "legacy".to_string(),
                    kind: "function".to_string(),
                    line_start: 1,
                    line_end: 2,
                    signature: Some("fn legacy()".to_string()),
                    parent_index: None,
                    decorators: None,
                }],
                edges: Vec::new(),
            })
            .unwrap();

        assert!(!store.concept_contract_current().unwrap());
        assert!(store.finalize_index_contracts_current().is_err());
        assert!(!store.concept_contract_current().unwrap());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_schema_object_drift_repairs_additively_and_stays_dirty() {
        let path = tmp_db("concept_schema_object_drift");
        let store = Store::open(&path).unwrap();
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());
        store
            .conn
            .execute_batch("DROP TRIGGER symbol_concepts_ai")
            .unwrap();
        assert!(!store.concept_contract_current().unwrap());

        store.ensure_concept_schema().unwrap();
        assert!(store.concept_schema_objects_current().unwrap());
        assert!(!store.concept_contract_current().unwrap());
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());

        store
            .conn
            .execute_batch(
                "DROP TRIGGER symbol_concepts_ai;
                 CREATE TRIGGER symbol_concepts_ai
                 AFTER INSERT ON symbol_concepts BEGIN
                     INSERT INTO symbol_concepts_fts(
                         rowid, name_search, path_search, signature_search,
                         documentation_search
                     ) VALUES (
                         new.symbol_id, new.name_search, new.path_search,
                         new.signature_search, new.documentation_search
                     );
                     INSERT INTO meta(key, value) VALUES ('unexpected', 'extra');
                 END;",
            )
            .unwrap();
        assert!(!store.concept_schema_objects_current().unwrap());
        store.ensure_concept_schema().unwrap();
        assert!(store.concept_schema_objects_current().unwrap());
        assert!(!store.concept_contract_current().unwrap());

        store
            .conn
            .execute_batch(
                "DROP TRIGGER symbol_concepts_graph_ai;
                 CREATE TRIGGER symbol_concepts_graph_ai
                 AFTER INSERT ON symbols BEGIN
                     INSERT INTO meta(key, value)
                     VALUES ('CONCEPT_NORMALIZATION_VERSION', 'dirty')
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value
                     WHERE meta.value <> excluded.value;
                 END;",
            )
            .unwrap();
        assert!(!store.concept_schema_objects_current().unwrap());
        store.ensure_concept_schema().unwrap();
        assert!(store.concept_schema_objects_current().unwrap());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_schema_contract_checks_and_repairs_every_fts_shadow_table() {
        for shadow in ["config", "data", "docsize", "idx"] {
            let path = tmp_db(&format!("concept_shadow_{shadow}"));
            let store = Store::open(&path).unwrap();
            store.finalize_index_contracts_current().unwrap();
            assert!(store.concept_contract_current().unwrap());

            store
                .conn
                .execute_batch(&format!("DROP TABLE symbol_concepts_fts_{shadow}"))
                .unwrap();
            assert!(!store.concept_schema_objects_current().unwrap());
            assert!(!store.concept_contract_current().unwrap());

            store.ensure_concept_schema().unwrap();
            assert!(store.concept_schema_objects_current().unwrap());
            assert!(!store.concept_contract_current().unwrap());
            store.finalize_index_contracts_current().unwrap();
            assert!(store.concept_contract_current().unwrap());
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn concept_shadow_repair_and_dirty_rebuild_are_one_transaction() {
        let path = tmp_db("concept_shadow_repair_atomic");
        let store = Store::open(&path).unwrap();
        store.finalize_index_contracts_current().unwrap();
        store
            .conn
            .execute_batch("DROP TABLE symbol_concepts_fts_data")
            .unwrap();
        assert!(!store.concept_schema_objects_current().unwrap());
        assert_eq!(
            store
                .meta_value(CONCEPT_NORMALIZATION_META_KEY)
                .unwrap()
                .as_deref(),
            Some(CONCEPT_NORMALIZATION_VERSION)
        );

        FAIL_CONCEPT_SCHEMA_AFTER_SHADOW_REPAIR.set(true);
        let result = store.ensure_concept_schema();
        FAIL_CONCEPT_SCHEMA_AFTER_SHADOW_REPAIR.set(false);
        assert!(result.is_err());
        assert!(!store.concept_schema_objects_current().unwrap());
        assert!(!store.concept_contract_current().unwrap());

        store.ensure_concept_schema().unwrap();
        assert!(store.concept_schema_objects_current().unwrap());
        assert!(!store.concept_contract_current().unwrap());
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_schema_repair_retires_orphaned_fts_shadow_tables() {
        let path = tmp_db("concept_orphan_shadows");
        let store = Store::open(&path).unwrap();
        store.finalize_index_contracts_current().unwrap();
        store
            .conn
            .execute_batch(
                "PRAGMA writable_schema = ON;
                 DELETE FROM sqlite_master
                 WHERE type = 'table' AND name = 'symbol_concepts_fts';
                 PRAGMA writable_schema = OFF;
                 PRAGMA schema_version = 99;",
            )
            .unwrap();
        assert!(!store.concept_schema_objects_current().unwrap());
        let orphan_count: u32 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name GLOB 'symbol_concepts_fts_*'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphan_count, 4);

        store.ensure_concept_schema().unwrap();
        assert!(store.concept_schema_objects_current().unwrap());
        assert!(!store.concept_contract_current().unwrap());
        store.finalize_index_contracts_current().unwrap();
        assert!(store.concept_contract_current().unwrap());
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn concept_schema_repair_retires_wrong_type_owned_objects() {
        for (name, corruption) in [
            (
                "shadow_view",
                "DROP TABLE symbol_concepts_fts_data;
                 CREATE VIEW symbol_concepts_fts_data AS SELECT 1 AS id, x'' AS block;",
            ),
            (
                "shadow_table",
                "DROP TABLE symbol_concepts_fts_data;
                 CREATE TABLE symbol_concepts_fts_data(
                     id INTEGER PRIMARY KEY, wrong_column TEXT
                 );",
            ),
            (
                "virtual_view",
                "DROP TABLE symbol_concepts_fts;
                 CREATE VIEW symbol_concepts_fts AS SELECT 1 AS rowid;",
            ),
            (
                "content_view",
                "DROP TABLE symbol_concepts_fts;
                 DROP TABLE symbol_concepts;
                 CREATE VIEW symbol_concepts AS SELECT 1 AS symbol_id;",
            ),
            (
                "trigger_view",
                "DROP TRIGGER symbol_concepts_ai;
                 CREATE VIEW symbol_concepts_ai AS SELECT 1 AS value;",
            ),
        ] {
            let path = tmp_db(&format!("concept_wrong_type_{name}"));
            let store = Store::open(&path).unwrap();
            store.finalize_index_contracts_current().unwrap();
            store.conn.execute_batch(corruption).unwrap();
            assert!(!store.concept_schema_objects_current().unwrap());

            store.ensure_concept_schema().unwrap();
            assert!(store.concept_schema_objects_current().unwrap());
            assert!(!store.concept_contract_current().unwrap());
            store.finalize_index_contracts_current().unwrap();
            assert!(store.concept_contract_current().unwrap());
            std::fs::remove_file(path).ok();
        }
    }

    #[test]
    fn a_newer_schema_is_refused_without_dropping_the_graph() {
        let path = tmp_db("newer_schema_refused");
        {
            let store = Store::open(&path).unwrap();
            store.upsert_file("src/lib.rs", 1, 1).unwrap();
            store
                .insert_symbol("kept", "function", "src/lib.rs", 1, 2, None, None)
                .unwrap();
            store.set_meta("schema_version", "10").unwrap();
        }
        let error = match Store::open(&path) {
            Ok(_) => panic!("a newer schema must be refused"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("10") && error.contains(SCHEMA_VERSION),
            "{error}"
        );
        assert!(error.contains("newer"), "{error}");
        let raw = Connection::open(&path).unwrap();
        let symbols: i64 = raw
            .query_row("SELECT count(*) FROM symbols", [], |row| row.get(0))
            .unwrap();
        let version: String = raw
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((symbols, version.as_str()), (1, "10"));
        drop(raw);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_newer_contract_is_refused_by_every_open_without_touching_the_graph() {
        let newer_extractor = {
            let (family, number) = crate::indexer::EXTRACTOR_CONTRACT_VERSION
                .rsplit_once("-v")
                .unwrap();
            format!("{family}-v{}", number.parse::<u64>().unwrap() + 1)
        };
        let newer_concepts = {
            let (family, number) = CONCEPT_NORMALIZATION_VERSION.rsplit_once("-v").unwrap();
            format!("{family}-v{}", number.parse::<u64>().unwrap() + 1)
        };
        for (name, key, stored, current) in [
            (
                "newer_extractor_refused",
                crate::indexer::EXTRACTOR_CONTRACT_META_KEY,
                newer_extractor.as_str(),
                crate::indexer::EXTRACTOR_CONTRACT_VERSION,
            ),
            (
                "newer_concepts_refused",
                CONCEPT_NORMALIZATION_META_KEY,
                newer_concepts.as_str(),
                CONCEPT_NORMALIZATION_VERSION,
            ),
            (
                "newer_dirty_concepts_refused",
                CONCEPT_NORMALIZATION_NEWEST_META_KEY,
                newer_concepts.as_str(),
                CONCEPT_NORMALIZATION_VERSION,
            ),
        ] {
            let path = tmp_db(name);
            {
                let store = Store::open(&path).unwrap();
                store
                    .insert_symbol("kept", "function", "src/lib.rs", 1, 2, None, None)
                    .unwrap();
                store.set_meta(key, stored).unwrap();
            }
            for (open_name, opened) in [
                ("open", Store::open(&path)),
                ("read-only", Store::open_read_only(&path)),
                (
                    "without migration",
                    Store::open_existing_without_migration(&path),
                ),
            ] {
                let error = match opened {
                    Ok(_) => panic!("{name}: {open_name} must refuse a newer contract"),
                    Err(error) => error.to_string(),
                };
                assert!(
                    error.contains(stored) && error.contains(current) && error.contains("newer"),
                    "{name}: {open_name}: {error}"
                );
            }
            let raw = Connection::open(&path).unwrap();
            let symbols: i64 = raw
                .query_row("SELECT count(*) FROM symbols", [], |row| row.get(0))
                .unwrap();
            let kept: String = raw
                .query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!((symbols, kept.as_str()), (1, stored), "{name}");
            drop(raw);
            std::fs::remove_file(&path).ok();
        }
    }

    #[test]
    fn an_older_contract_still_opens_for_rebuild() {
        let path = tmp_db("older_contract_opens");
        {
            let store = Store::open(&path).unwrap();
            store
                .set_meta(
                    crate::indexer::EXTRACTOR_CONTRACT_META_KEY,
                    "mmcg-extractors-v1",
                )
                .unwrap();
            store
                .set_meta(CONCEPT_NORMALIZATION_META_KEY, CONCEPT_CONTRACT_DIRTY)
                .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(!store.extractor_contract_current().unwrap());
        drop(store);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn finalizing_records_the_newest_concept_contract() {
        let path = tmp_db("newest_concept_contract");
        let store = Store::open(&path).unwrap();
        store.finalize_index_contracts_current().unwrap();
        store.mark_concept_contract_dirty().unwrap();
        assert_eq!(
            store
                .meta_value(CONCEPT_NORMALIZATION_NEWEST_META_KEY)
                .unwrap()
                .as_deref(),
            Some(CONCEPT_NORMALIZATION_VERSION)
        );
        drop(store);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_schema_missing_an_added_column_is_not_current() {
        let path = tmp_db("added_column_missing");
        let store = Store::open(&path).unwrap();
        assert!(store.schema_current().unwrap());
        store
            .conn
            .execute_batch("ALTER TABLE fact_sources DROP COLUMN signature_value")
            .unwrap();
        assert!(!store.schema_current().unwrap());
        drop(store);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_failed_column_migration_fails_the_open_and_keeps_the_old_schema() {
        let path = tmp_db("failed_column_migration");
        {
            let store = Store::open(&path).unwrap();
            store.upsert_file("src/lib.rs", 1, 1).unwrap();
            store
                .conn
                .execute_batch(
                    "PRAGMA foreign_keys = OFF;
                     DROP TABLE semantic_sources;
                     CREATE VIEW semantic_sources AS SELECT 1 AS id;",
                )
                .unwrap();
            store.set_meta("schema_version", "8").unwrap();
        }
        assert!(Store::open(&path).is_err());
        let raw = Connection::open(&path).unwrap();
        let files: i64 = raw
            .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
            .unwrap();
        let version: String = raw
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((files, version.as_str()), (1, "8"));
        drop(raw);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_live_snapshot_directory_is_registered_for_exit_cleanup() {
        let path = tmp_db("snapshot_directory_registry");
        drop(Store::open(&path).unwrap());
        let snapshot = Store::open_read_only(&path).unwrap();
        let directory = snapshot
            ._snapshot_dir
            .as_ref()
            .unwrap()
            .0
            .path()
            .to_path_buf();
        let registered = || SNAPSHOT_DIRECTORIES.lock().unwrap().contains(&directory);
        assert!(registered());
        drop(snapshot);
        assert!(!registered() && !directory.exists());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn opening_a_current_index_needs_no_write_lock() {
        let path = tmp_db("current_open_without_write_lock");
        drop(Store::open(&path).unwrap());
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let reopened = Store::open(&path);
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(reopened.is_ok(), "{:?}", reopened.err());
        drop(reopened);
        drop(writer);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn opening_an_index_after_a_file_commit_needs_no_write_lock() {
        let path = tmp_db("open_after_commit_without_write_lock");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .commit_file(PendingFile {
                    path: "src/lib.rs".to_string(),
                    mtime: 1,
                    content_sha256: "hash".to_string(),
                    language: "rust".to_string(),
                    symbols: vec![PendingSymbol {
                        name: "run".to_string(),
                        kind: "function".to_string(),
                        line_start: 1,
                        line_end: 2,
                        signature: Some("fn run()".to_string()),
                        parent_index: None,
                        decorators: None,
                    }],
                    edges: Vec::new(),
                })
                .unwrap();
            store
                .insert_symbol("tool", "function", "tests/t.rs", 1, 2, None, None)
                .unwrap();
        }
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let reopened = Store::open(&path);
        writer.execute_batch("ROLLBACK").unwrap();
        let reopened = reopened.unwrap();
        let production: Vec<(String, bool)> = reopened
            .conn
            .prepare("SELECT file_path, production FROM symbols ORDER BY file_path")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<SqlResult<_>>()
            .unwrap();
        assert_eq!(
            production,
            vec![
                ("src/lib.rs".to_string(), true),
                ("tests/t.rs".to_string(), false)
            ]
        );
        drop(reopened);
        drop(writer);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn dependency_cycles_never_join_imports_across_languages() {
        let path = tmp_db("dep_cycles_cross_language");
        let store = Store::open(&path).unwrap();
        let python = store
            .insert_symbol("<module>", "module", "a.py", 1, 100, None, None)
            .unwrap();
        let rust = store
            .insert_symbol("<module>", "module", "b.rs", 1, 100, None, None)
            .unwrap();
        store
            .insert_symbol("run", "function", "a.py", 10, 20, None, None)
            .unwrap();
        store
            .insert_symbol("helper", "function", "b.rs", 10, 20, None, None)
            .unwrap();
        store
            .insert_edge(python, None, "helper", "imports", 1)
            .unwrap();
        store.insert_edge(rust, None, "run", "imports", 1).unwrap();
        let typescript = store
            .insert_symbol("<module>", "module", "c.ts", 1, 100, None, None)
            .unwrap();
        let javascript = store
            .insert_symbol("<module>", "module", "d.js", 1, 100, None, None)
            .unwrap();
        store
            .insert_symbol("render", "function", "c.ts", 10, 20, None, None)
            .unwrap();
        store
            .insert_symbol("mount", "function", "d.js", 10, 20, None, None)
            .unwrap();
        store
            .insert_edge(typescript, None, "mount", "imports", 1)
            .unwrap();
        store
            .insert_edge(javascript, None, "render", "imports", 1)
            .unwrap();
        store
            .conn
            .execute_batch(
                "UPDATE symbols SET language = CASE substr(file_path, -3)
                 WHEN '.py' THEN 'python' WHEN '.rs' THEN 'rust'
                 WHEN '.ts' THEN 'typescript' ELSE 'javascript' END",
            )
            .unwrap();

        let (cycles, truncated) = store.dependency_cycles(None, 2).unwrap();
        assert!(!truncated);
        assert_eq!(cycles, vec![vec!["c.ts".to_string(), "d.js".to_string()]]);
        let (members, truncated) = store
            .dependency_cycle_members(&["a.py".to_string(), "c.ts".to_string()])
            .unwrap();
        assert!(!truncated);
        assert_eq!(members, vec!["c.ts".to_string()]);
        drop(store);
        std::fs::remove_file(&path).ok();
    }
}
