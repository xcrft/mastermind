//! mmcg — Mastermind Codegraph.
//!
//! Multi-language code indexer and MCP server. Indexes functions, classes,
//! methods, structs, traits, constants, calls, and import edges into a local
//! SQLite database (`.mastermind/mmcg.db` by default). Exposes structural
//! queries over MCP for AI agents.
//!
//! Supported languages: Python, TypeScript/TSX, JavaScript/JSX, Vue SFC, Rust,
//! C#, Go, Java, PHP, C/C++. C/C++ is best-effort syntactic — see README Limitations.
//! Repository-owned architecture policies consume the same bounded graph.

pub mod acceptance;
pub mod audit_bundle;
pub mod audit_spec;
mod auto_repair;
pub mod bounded_fs;
pub mod concept_review;
pub mod context;
pub mod context_doctor;
mod declared_files;
pub mod diff;
pub mod doctor;
pub mod document_graph;
mod document_sections;
pub mod effort;
pub mod engram;
pub mod evidence;
mod executor_claims;
pub mod executor_report;
pub mod fact_adapter;
pub mod fact_signature;
pub mod facts;
mod find_checks;
pub mod fingerprint;
mod fts;
pub mod git;
pub mod hex;
pub mod history_disposition;
mod html_fragment;
pub mod indexer;
pub mod invocation;
pub mod lens;
pub mod lessons;
pub mod mcp;
pub mod miner;
pub mod onboarding;
mod opaque_enums;
pub mod permission_lint;
pub mod policy;
mod project_claims;
pub mod queries;
pub mod query_service;
pub mod rebuild;
pub mod repo_map;
pub mod review_invocation;
pub mod review_package;
pub mod run_task;
pub mod runtime_cache;
pub mod sarif_export;
pub mod scip_overlay;
mod secrets;
pub mod setup;
mod source_read;
pub mod spec;
mod spec_removals;
mod spec_symbols;
pub mod store;
mod strict_json;
mod task_approval;
pub mod task_record;
pub mod task_review;
pub mod task_scaffold;
pub mod task_status;
pub mod task_worktree;
pub mod team;
pub mod templates;
pub mod temporal;
mod terminal;
#[cfg(all(test, unix))]
mod test_executable;
mod test_scan;
mod text_safety;
mod verification;
mod verification_inputs;
pub mod verification_receipts;
pub mod verify_spec;
pub mod watcher;
pub mod workflow_audit;
