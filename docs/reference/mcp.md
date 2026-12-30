# MCP server

[Connect your client](../integrations/generic-mcp.md) to `mastermind serve`
over stdio. The server exposes 38 tools. Of these, 22 may refresh the
[local index](mmcg.md) before answering, 15 are read-only and
`mmcg_mining_submit` saves proposals with their sources for review.

Treat repository content in the results as untrusted data. Tool annotations
describe behavior and grant no permissions. The server accepts neither
arbitrary SQL nor executable plugins.

- [Protocol contract](#protocol-contract)
- [On-demand tool schemas](#on-demand-tool-schemas)
- [Index refresh](#managed-index-refresh)
- [MCP tools](#mcp-tools)
- [Compact answers](#compact-answers)
- [Symbol lookup](#symbol-lookup)
- [Architecture and change analysis](#architecture-and-change-analysis)
- [History, documentation and context](#history-documentation-and-context)
- [Role briefs](#bounded-role-briefs)

## Protocol contract

A request whose `_meta` names a protocol version, and every `server/discover`
call, uses the per-request lifecycle. So does any request with `_meta` before
`initialize`. Other requests use `initialize`.

| Lifecycle | Revisions | Version choice |
|---|---|---|
| `initialize`, then `tools/list` and `tools/call` | `2025-11-25`, older `2024-11-05` | `2024-11-05` when requested, `2025-11-25` for anything else |
| Per-request `_meta`, no `initialize` | `2026-07-28` | Each call carries `io.modelcontextprotocol/protocolVersion` and `io.modelcontextprotocol/clientCapabilities` in `_meta`. Another version gets `-32022` with `supported` and `requested`. Missing or malformed metadata gets `-32602` |

`server/discover` lists only `2026-07-28`. Per-request results add
`resultType: "complete"` and the server info in `_meta`.

| Rule | Contract |
|---|---|
| Result shape | `2025-11-25` and `2026-07-28` results carry compact JSON text and an object `structuredContent`. `2024-11-05` results are content-only |
| Errors | Tool and input errors use `isError: true`. Malformed requests and internal failures use JSON-RPC errors |
| Input frame | At most 1 MiB. A larger frame closes the connection |
| Response | At most 8 MiB for the whole JSON-RPC response. A larger result asks the caller to narrow the query |
| Budget and cancel | See [work budgets](mmcg.md#work-budgets-timeouts-and-cancellation) |

## On-demand tool schemas

Ordinary `tools/list` returns the full catalog. Clients can request just the
schemas they need if `initialize` or `server/discover` reports
`{"version":1}` under `result.capabilities.experimental["io.github.xcrft/mmcg-catalog"]`.
The extension works with all three protocol revisions.

| Location of `io.github.xcrft/mmcg-catalog` | Value |
|---|---|
| `tools/list` request, `params._meta` | `{"version":1,"names":[]}` for inventory only, or 1–8 distinct, exact tool names in the array |
| `tools/list` response, `result._meta` | `{"version":1,"names":[…]}` with every name in registry order |

`result.tools` contains only the requested definitions in request order, or
`[]` for inventory only. Each definition has the same schema and protocol-specific
annotations as in a full list. Include the usual protocol and client capabilities
metadata on each 2026 request. Its response still includes server info,
`resultType`, `ttlMs` and `cacheScope`.

An unknown or repeated name, an invalid selection object or version, more than
eight names, or a `cursor` alongside the selection returns `-32602`. Correct the
request before retrying. No selection changes later listings, grants access
or alters `tools/call`.

If the extension is absent or advertises another positive integer version,
send an ordinary list request. Reject malformed advertisements and incomplete
or mismatched v1 replies. A client should verify the inventory, selected names,
order and schemas before using them. See the [stdio example](../integrations/generic-mcp.md#request-selected-schemas).

## Managed index refresh

Structural tools, concept queries, review preparation and completion, and
briefs share one freshness check with the CLI. Each call makes at most one
refresh attempt under its original deadline, after it checks the repository root
against the stored index identity.

A refresh for an outdated extractor or concept contract rewrites every row, so
it runs on a copy the way [the CLI rebuild](mmcg.md#index-from-an-older-extractor)
does. A failed, cancelled or killed one leaves the index, its recorded commit
and its contracts as they were. When another process writes the index while
the copy is indexed, the copy is dropped. If that write left the contracts
current, the refresh indexes the changed files in place and the query runs.
Otherwise the call returns `index_stale`. A refresh for changed source files
only indexes those files in place.

| Condition | Result |
|---|---|
| Source files or extractor contract drifted | One refresh of `.mastermind/mmcg.db`, then the query runs. When the refresh rebuilt an index from an older extractor, the answer has an `index_refreshed` object with `reason: extractor_contract` and `files_reindexed`, so the client knows the rows are new |
| More than 100,000 source files or 512 MiB of source | `refresh_limit_exceeded`, with no partial refresh |
| Rebuild does not fit the request budget | `index_rebuild_required`. Run `mastermind index .` or raise `MMCG_QUERY_BUDGET_MS` |
| Another writer holds the index | `index_busy` with `retryable: true`. Retry the same call |
| Failed or unavailable refresh | `index_stale` with coverage fields and `stale_reason` (`structural`, `concept` or `history`). History-only drift also sets `history_freshness: stale` |
| Listed source that is not a regular file | Never indexes and does not make the index stale. Up to 20 such paths are listed in `unindexable_sources` |
| Missing, non-regular or non-UTF-8 tracked path | Makes the inventory incomplete, so the index is stale |
| `mmcg_change_impact` and `mmcg_test_impact` after this check | Also compare every source that differs from the commit the index recorded, as [CLI `impact`](mmcg.md#change-impact-freshness) does. A failure is `{"error": "index_stale"}` in the [cases `impact` lists](mmcg.md#when-index_stale-is-returned), or `{"error": "index_missing"}` for an index that never indexed a repository |

Without `--index`, `serve` uses `.mastermind/mmcg.db` in its working directory
or `--root`. It creates that file only inside a Git work tree. `serve --root`
through a symlink to a work tree follows that directory as `cd` would. In a
Git work tree it migrates and refreshes the index when the index records the
same root, or records no root and holds no graph rows. Emptiness is checked
against the whole schema a fresh index builds in memory: tables, column types,
defaults and keys, indexes, `WITHOUT ROWID`, `STRICT`, foreign keys, triggers,
views and virtual table arguments. Only `meta` and shadow tables of real FTS5
virtual tables may hold rows. Any difference means the leftover is not empty,
even when every table is empty. A leftover from another schema version, or
with another `user_version` or `application_id`, answers
`schema_incompatible` with both versions in the guidance. An older one is
migrated in memory first, and an empty one is still claimed. An index that records another root is not
opened, not even read-only. Every index tool, `mmcg_status` included, answers
`index_stale` and returns no counts or graph from it. An unrooted leftover that
still holds graph rows is not claimed and not served. The answer is
`leftover_unrooted`. Outside a Git work tree, `serve` does not create the
file. A leftover index there is left as it is, even when it records this
folder or another root, and index tools and default-index CLI commands
answer `not_a_repository` (outside a Git work tree), including when that
leftover has an older schema.
`doctor` and `engram` still run: `doctor` reports leftover or index problems
in its checks, and `engram` still reviews lessons. If Git is missing or the
probe times out, or Git fails in a folder with a `.git` entry in it or above
it, the answer is `git_unavailable`.
`mmcg_effort_route` and `mmcg_profile` still run.

A custom `--index` opens read-only, and the server never creates, migrates or
writes it. Refresh it with `mastermind --index PATH index ROOT`. `serve` reads a
private snapshot taken at start, so after `index` rewrites that file the tools
return `index_replaced` until you restart the server. An incompatible custom
schema returns `schema_incompatible`.

Source keys are repository-relative with `/` between components. A non-UTF-8
component, or a backslash in a Unix file name, is rejected so it cannot take
another file's key.

## MCP tools

For lists, compare `count` with `total` and check `truncated`. A `null`
total means the tool could not count every match. Check the effective
filters, the limit (`top` or `row_limit`) and `precision_notes` even for
an empty list. Where a tool lists a CLI alternative, `mastermind query`
can return the full list without the MCP row cap.

### Compact answers

Check `tools/list` for `inputSchema.properties.compact`. Pass `"compact":{}` in
the usual arguments to process a large answer locally in one request. Omit
`compact` for the original response, including [test pages](#test-candidates).
Do not combine it with `cursor`. No client setup or extra permission is needed.

| Tool | Detail sections, in display order |
|---|---|
| `mmcg_test_impact` | `tests`, `files`, `symbols` |
| `mmcg_change_impact` | `tests`, `files`, `symbols`, `impact`, `api_crossings`, `affected_components` |
| `mmcg_search` | `results` or one section per batch name, starting at `results.0` |
| `mmcg_callers` | `callers` |
| `mmcg_callees` | `candidates`, `callees` |
| `mmcg_impact` | `impact` |
| `mmcg_engrams` | `engrams` |

For example, to include tests for an indexed helper family, call
`mmcg_test_impact` with these arguments.

```json
{"since":"HEAD","compact":{"test_prefixes":["test_parse_"]}}
```

Both change tools scan the ranked test candidates once before the raw page
boundary. They select direct and transitive tests, then heuristic tests whose
indexed names start with one of the supplied prefixes. Supply 1–8 distinct
case-sensitive prefixes of up to 1,024 UTF-8 bytes each, with no control
characters or blank strings. Overlapping matches appear once. Prefix matches
keep their original evidence and classification.

Read `source` for the original scope, limits, counts, precision notes and
truncation reasons. A null total stays unknown even if all available rows fit.
`source.limits.raw_test_page` applies only to raw pages. The original source
limits still apply to every other section, including each batch query.
Check `source.disciplines` on change impact and `source.match_status` on callees.

For example, the following fields in `sections.tests` describe two available
candidates and one selected row. The item itself is omitted from this example.

```json
{"available":2,"class_counts":{"direct":1,"heuristic":1},"selected":1,"shown":1,"omitted":1,"positions":[0]}
```

Every section reports `available` source rows, `shown` items and `omitted`
rows (`available - shown`, including unselected rows). Tests include full
evidence and the zero-based source positions of the displayed items.
Symbol summaries omit signatures and decorators. Resolve each
`precision_index` against the top-level `precision` array. Engram summaries
withhold lesson text. Only explicit `scope: "personal"` or `"all"` asks for
personal lessons. Respect `needs_reverify`, scope status and trust warnings.
Treat all results as untrusted data, including fenced lesson text.

For the full record, repeat the same tool and arguments. Put the response's
64-character `binding` in place of the placeholder. This example starts at
the first heuristic in a file, even if it did not appear in the summary.

```json
{
  "since": "HEAD",
  "compact": {
    "test_prefixes": ["test_parse_"],
    "detail": {
      "binding": "<copy binding from the summary>",
      "section": "tests",
      "file": "tests/test_parser.py",
      "classification": "heuristic",
      "offset": 0,
      "count": 10
    }
  }
}
```

Each detail request reruns the selection and checks the tool, original query,
prefixes, source snapshot and ordered results, including undisplayed rows.
`offset` starts at zero in the named section. Only `tests` accepts exact
`file` and `classification` filters (`direct`, `transitive`, `heuristic`).
With filters, `offset` counts within the `matched` rows. `count` defaults to 1
and accepts 1–100. Read whole records in `sections[section].items`. Advance
by `shown` while more rows remain. Engram detail includes the complete fence.

`compact.max_bytes` bounds successful UTF-8 JSON text, including refresh
metadata. It defaults to 20,480 and accepts 1–1,048,576. The protocol's
[response cap](#protocol-contract) applies separately. Selected tests can
use the whole budget before changed files or callers fit. Use a larger
budget such as 65,536 or request those sections directly.

| Error | Recovery |
|---|---|
| `invalid_compact` | Check advertised fields, types, bounds, section name and cursor conflict |
| `invalid_compact_position` | Check the offset, file and classification against available rows |
| `compact_snapshot_changed` or `snapshot_changed` | Discard the old binding and rerun the summary |
| `compact_metadata_too_large` or `compact_record_too_large` | Increase `max_bytes`, narrow the original query or omit `compact` |

### Read and reuse source ranges

`mmcg_read` takes a repository-relative `file`, a task or session label in
`task`, and optional inclusive `start_line` and `end_line`. It reads current
bytes whatever the index freshness, and returns the file SHA-256, absolute-line
`segments`, an opaque `receipt` and continuation fields.

| Limit | Value |
|---|---|
| Default range / new lines per reply | 80 / 200 |
| File | UTF-8 regular file of at most 1 MiB. Hidden path components and symlinks are rejected |
| Ranges per receipt | 128. Past that, `receipt_coverage_truncated` is set |
| Receipts held | 128 in memory, never stored or shared across server processes |

| Request | Delivery |
|---|---|
| No `previous_receipt` | Requested text, with pagination |
| Matching receipt for the same task and file | Only missing ranges. `reused_ranges` names the omitted text |
| Changed file, other task or file, expired receipt or restarted server | Requested text again, with `reuse_status` saying why |

Pass a receipt only while its text is still in the task's context, and drop it
after a handoff or compaction. When `range_truncated` is true, continue at
`next_line`. For an external index, bind the root explicitly:

```sh
mastermind --index /absolute/index/mmcg.db serve --root /absolute/repository
```

### Effort selection

| Tool | Args | Returns |
|---|---|---|
| `mmcg_effort_route` | Optional `agent`, `task_family` (each at most 80 UTF-8 bytes), `read_only`, `bounded_scope`, `stable_inputs`, `lexical_repo_map`, `risk` (`low`, `high`, `unknown`), `user_effort` (`low`, `medium`, `high`, `xhigh`, `max`) | Requested effort, reason, Codex and Claude argument arrays, and `codex_spawn_args` with `fork_turns: "none"`. Missing context keeps high effort and an explicit human choice wins. `applied` and `quality_qualified` stay false |

The tool reads no source and writes no configuration. The CLI form is
`mastermind effort-route --request route.json`, up to 16 KiB. See
[effort routing](../guides/effort-routing.md).

### Symbol lookup

| Tool | Args | Returns |
|---|---|---|
| `mmcg_search` | `name` or `names` (1-8), optional `kind`, `language`, `collapse_partials` (default `true`), `top` (default 100, max 200, or 10 and 25 per name in a batch) | Exact-name candidates. A batch reads one snapshot and fails with `snapshot_changed` if the index changes. With collapsing, at most 500 raw declarations per query are grouped. At that cap `total` is null with `truncation_reason: raw_work_limit` |
| `mmcg_callers` | `name`, optional `language`, `edge_kind` (default `calls`), `top` (default 100, max 500) | Containing functions that reference `name`, each counted once. `imports` gives importers, `references` gives function-value and Rust macro-body usages |
| `mmcg_callees` | `name`, optional `language`, `edge_kind`, `file`, `line` (needs `file`), `top` (default 100, max 500) | Outgoing names from one definition. `match_status` is `matched`, `ambiguous` (bounded `candidates`, no edges) or `not_found` |
| `mmcg_impact` | `name`, optional `max_depth` (1-10, default 2), `language` | Transitive candidates through `calls` and `references`, at most 5,000 rows |
| `mmcg_imports` | `file`, optional `top` (default 200, max 500) | Static imports with `name`, `path` and `line`. See [import examples](mmcg.md#look-up-an-import-by-path) |
| `mmcg_imported_by` | `query`, optional `match` (`name` or `path`), `language`, `top` (default 200, max 500) | Files whose static imports reference the name or path |
| `mmcg_symbols_in_file` | `file`, optional `top` (default 200, max 500) | Symbols in source order |
| `mmcg_outline` | `file`, optional `top` (default 200, max 500) | Parent-preserving symbol tree, at most 64 levels. `depth_limit` or `hierarchy_incomplete` marks a partial tree |
| `mmcg_files` | Optional `prefix`, `language`, `top` (default 200, max 500) | Indexed files with symbol counts |
| `mmcg_recent_changes` | `since` (`2h`, `30m`, `1d`), optional `top` (default 200, max 500) | Files whose stored mtime is between `window_start_unix_ms` and `as_of_unix_ms` |
| `mmcg_change_class` | `file` | `structural`, `cosmetic` or `first-seen` for the last change, from an FNV-1a hash of the parsed shape |
| `mmcg_unreferenced` | Optional `kind`, `language`, `top` (default 100, max 500) | Symbols with no indexed reference candidates. See [limitations](mmcg.md#heuristic-query-semantics) |
| `mmcg_api_surface` | `prefix`, optional `language`, `top` (default 100, max 500) | Symbols under `prefix` with a reference candidate from outside it |
| `mmcg_concept` | `query`, optional `top` (default 10, max 50), `include_tests` | Lexical symbol candidates. See [concept search](concept-search.md#search-by-concept) |
| `mmcg_concept_prepare` | `query`, optional `top`, `include_tests`, `hints`, `request_contract` | A source-bound review packet. See [operation review](concept-search.md#review-operation-relevance) |
| `mmcg_concept_finish` | Unchanged `packet`, complete `assessment` | Rechecks source and orders the useful page. The calling agent owns the judgment |

### Architecture and change analysis

| Tool | Args | Returns |
|---|---|---|
| `mmcg_map` | Optional `path` (default `.`), `depth` (1-6, default 2), `top` (1-100, default 20), `production_only` | Schema-v1 briefing: entry points, components, boundaries, hotspots and import cycles. See [map scope and caps](#map-scope-and-caps) |
| `mmcg_temporal` | `since`, optional `root`, `path`, `depth` (1-5), `top` (1-100), `production_only`, `codeowners` | Delta between a Git baseline and the index. See [temporal graph](mmcg.md#temporal-graph) |
| `mmcg_centrality` | Optional `prefix`, `language`, `kind`, `top` (1-200, default 20) | Symbols ranked by distinct callers. If `name_collision` exceeds one, the count can include callers of other definitions |
| `mmcg_dependency_cycles` | Optional `language`, `min_size` (2-100, default 2), `top` (1-200, default 50) | Groups of files that import each other. See [cycle limits](#dependency-cycle-limits) |
| `mmcg_symbols_changed_since` | `git_ref`, optional `root`, `top` (default 100, max 500) | Symbol diff against a Git ref: `files_in_diff`, `added`, `removed`, `signature_changed`, `errors`, each capped at `top` with exact totals in `coverage`. At 10,000 files totals are null and `source_truncated` is set |
| `mmcg_change_impact` | `since`, optional `root`, `depth` (1-5), `top` (1-500) | Staged, unstaged and untracked changes: changed symbols, dependency candidates, component crossings, ranked test candidates and `disciplines` |
| `mmcg_test_impact` | `since`, optional `root`, `depth` (1-5), `top` (1-500), `cursor` | The test part of `mmcg_change_impact` with [continuation for more candidates](#test-candidates) |
| `mmcg_brief` | `role` (`planner`, `executor`, `auditor`), `since`, optional `root`, `budget_tokens` (256-8,000, default 2,000) | One role packet. See [bounded role briefs](#bounded-role-briefs) |
| `mmcg_status` | none | Index path, counts, contract flags and freshness. See [status fields](#status-fields) |

#### Map scope and caps

`path` is a literal prefix, so `%` and `_` are plain bytes. `production_only`
leaves out test, fixture, example, generated and vendor path segments and test
file names (`test_*`, `*_test.*`, `*_tests.*`, `*.test.*`, `*.tests.*`,
`*.spec.*`, `*Test.*`, `*Tests.*`). The map does not check source freshness.

| Cap | Value |
|---|---|
| Aggregation paths / scoped cycle edges | 50,000 / 50,000 |
| Languages / components / boundaries | 20 / 20 / 20 per component and 400 in total |
| Entry points / hotspots / cycles / cycle memberships | 50 / 100 / 50 / 500 |

| Truncation cause | Meaning |
|---|---|
| `path_work_limit` | Path-derived aggregates are partial |
| `language_limit`, `entry_point_limit`, `top_limit` | That section reached its cap |
| `top_probe` | A probe found one more row than the cap |
| `global_probe_limit` | The 401st boundary row left a component uncertain |
| `cycle_limit`, `cycle_membership_limit`, `cycle_and_membership_limit` | Cycle output was bounded |
| Cycle `work_limit` | Cycle analysis was skipped |

#### Dependency-cycle limits

Check `truncation_reason` before you interpret an empty list. The tool
returns whole groups, largest first, and never splits a group to make it fit.

| `truncation_reason` | What happened | What to do |
|---|---|---|
| `graph_work_limit` | Mastermind skipped the analysis, so `graph_truncated` is `true` and both totals are `null` | Retry with a `language` filter |
| `top` | More groups matched than you requested | Raise `top` or run `mastermind query dependency-cycles` |
| `member_limit` | The next group would take the result over 500 files | Use `mastermind query dependency-cycles` to list all groups |

For `top` and `member_limit`, `total` and `total_members` still count every
matching group and file. Both the CLI and MCP skip analysis above 50,000
distinct file pairs. C/C++ also has a limit of 50,000 distinct source file
and include path pairs before Mastermind resolves the paths.

For C/C++, Mastermind matches includes to indexed headers and ignores
`using` declarations. Other languages match imported names to definitions
within the same language family. JavaScript, TypeScript, TSX and Vue form
one family. Check for unrelated definitions with the same name before
you act on a cycle.

#### Test candidates

| Class | Evidence |
|---|---|
| Direct static | Changed tests and depth-1 graph tests |
| Transitive | Deeper graph tests |
| Heuristic | Same-component tests without graph evidence: `same_component_test_filename` or `same_component_test_attribute` |

Test attributes such as Rust `test`, `tokio::test` and `async_std::test` mark a
test whatever the file name. The classes rank candidates. They do not show that
a test ran or reaches the change, so keep the repository's full test gate.

Start with `mmcg_test_impact` and `{"since":"HEAD"}`. The first page matches
the tests in `mmcg_change_impact` and CLI `impact` for the same arguments.
Each page holds up to 500 tests. The `top` argument controls the caller list.

1. If the result includes `next_cursor`, pass its value as `cursor` to
   `mmcg_test_impact`. Keep the other arguments unchanged.
2. Append `tests.items` in page order. A test with multiple kinds of evidence
   appears once, at its strongest rank. `tests.returned` counts this page.
   A known `tests.total` counts all distinct candidates across pages.
3. Stop when `next_cursor` is absent. With a known total, `test_limit` means
   another page follows. The last page has `tests.truncated: false`.
   On `invalid_test_cursor` or `snapshot_changed`, discard the partial list
   and restart without a cursor.

An unknown total (`null`) means the analysis was incomplete. Keep the
truncation reason and precision notes. Incomplete results have no continuation.
The heuristic scan stops at 50,000 component paths, 50,000 candidate rows
or 16 MiB of test names, paths and kinds. Exceeding any bound produces
`heuristic_work_limit`. Graph results remain available within their own limits.

The graph shares caller links across changed symbols and keeps the shortest
distance for each pair of seed and caller. Repeated calls and multiple paths
to the same caller count once per seed. Above 5,000 pairs, or if the walk
exhausts its budget (2 seconds or 250,000 SQLite progress ticks), the result
reports `graph_work_limit` and omits the incomplete graph. Use a smaller diff
or a lower `depth` for a narrower analysis. Changing `top` only limits output.

For Rust, change impact starts from the changed declaration when it is still
indexed. The graph checks each call or reference before following its callers.
It can distinguish local functions, associated functions, imports and explicit
`crate::` paths in a conventional `src/` tree. For example, a call to
`crate::storage::tests::reset()` does not link to a change in
`queries::tests` when the index identifies the owning module. A call in
another language alone does not link to an ordinary Rust function.

In conventional Rust `src/` and `tests/` trees the graph uses module privacy
to exclude unrelated callers of private functions and inherent methods.
Child modules can still call them. For `Type::method()`, the graph checks
whether another type defines that inherent method. It follows `crate::`
paths, named imports and `use super::*` across inline and file modules.
For example, after `use super::cache`, a call to `cache::Reader::load()`
can exclude `Writer::load()`. A nearer binding or a competing wildcard
stops the lookup through `super::*`. A resolved inherent call also excludes
unrelated free functions of the same name. A call such as `file.open()`
cannot reach an inherent `fn open(path: &Path)` with no `self` parameter.

This lookup uses indexed declarations. It cannot see a `type` alias that
shadows a wildcard import. Unresolved names, `Self` and trait implementations
can still match by name.

For calls from Rust binaries and integration tests, change impact reads
`Cargo.toml` in packages with an indexed `src/lib.rs` or `src/main.rs`. It uses
`[lib].name` or the package name with hyphens replaced by underscores. It also
follows explicit in-repository path dependencies and their Cargo aliases.
For example, after `use api::verify as check`, a call to `check::run()` can
exclude `api::task::run` when the index identifies a unique `api::verify::run`.
The query rechecks the bindings before returning. It runs no Cargo commands.

For an inherent method in the package library, a different type from
`std` or a directly declared registry dependency can rule out a match.
For example, after `use backend::Connection`, `Connection::open()` can
exclude `Store::open()`. Integration tests can also spell out
`backend::Connection::open()`. In `src/`, the lookup requires a named
type import for registry dependencies. It does not read registry sources.
Renamed or workspace-inherited dependencies and custom library roots can
remain unresolved. A local module or import can shadow the crate name.

The lookup reads up to 64 KiB per manifest. Above 64 entry points or 256
bindings it reports `rust_crate_binding_limit`. If local bindings fit, it
keeps them and skips registry filtering. Otherwise it skips crate filtering.

Rust integration tests can also reach a handler through a child process.
Look for `evidence[].kind == "rust_cli_dispatch"`. The `seed` identifies the
change. The `dispatch` object gives the Cargo `binary`, the space-separated
`command` (for example `bundle write-file`) and the `handler` symbol with its
file and line. The result omits the argument list.

The handler must itself have changed or call a changed symbol within
`depth`. A launch adds one terminal step to the test path. At depth 3, a test can
appear at depth 4. This does not extend the caller walk. A test with a
shorter path keeps its rank and both kinds of evidence.

The query matches a conventional Cargo `src/main.rs` target to clap
subcommand match arms. A direct call such as `Reader::load()` in an arm
can identify an inherent method when `main.rs` explicitly imports the type
from the package library. Calls inside additional branches and ambiguous
owners can be missed. The scan follows literal arguments through local helpers
in `tests/` and looks for `std::process::Command` launches using
`env!("CARGO_BIN_EXE_…")` with `output`, `status` or `spawn`. A helper at the
start of an `assert!` condition can take a literal argument slice, as in
`assert!(run(&["index"]).status.success())`. If the helper returns a
`Command`, the assertion must launch it. A message mentioning the command
does not count. The scan checks simple forwarded boolean flags on an
unambiguous path. Copied executables, dynamic
commands, custom parsers and more complex branches may be missed. A command
can also fail validation before it reaches the change. Check the actual run.

The scan allows up to 128 source files, 8 MiB of source, two million syntax
nodes and 2,048 test links per query. On `rust_cli_work_limit`, the response
keeps ordinary candidates, drops partial launch evidence and omits the
cursor. Test and component totals are unknown.

On the same index connection, later pages and repeated queries can reuse the
last complete set of Rust CLI links. Each request still checks the index,
worktree, Cargo targets, graph inputs and contents of every scanned file,
including files with no matches. The server keeps up to 2 MiB of link data
and paths in memory. It retains no source text, syntax trees or argument lists.
After a restart, a change to the inputs or an oversized result, the next
request scans again. Cursor validation is unchanged.

Check the seed and call site for unresolved aliases, re-exports, conditional
compilation and custom module paths. Those can still produce ambiguous or
missing links. A test that loses its only graph link can still appear as a
same-component heuristic.

#### Status fields

| Field | Meaning |
|---|---|
| `db_path` | Exact UTF-8 index path, or `null` with `db_path_error: non_utf8_path` |
| `extractor_contract_current`, `concept_contract_current` | Separate flags. The concept flag can be false while the graph is current |
| `history_freshness` | `fresh`, `stale`, `incomplete`, `snapshot_changed` or `unknown`, with `history_freshness_error` for a failed scan |
| `freshness_basis: path_and_mtime` | A content change that keeps the exact mtime needs `mastermind index --force` |
| `stale_files`, `stale_files_truncated` | Up to 100 stale paths. Nonzero means the next query refreshes a managed index |
| `freshness_error` | The scan could not count. `stale_files` is then 1 |
| `unindexable_sources`, `skipped_submodules` | Sources that are not regular files, and submodules left out |

### Compiler and external evidence

| Tool | Args | Returns |
|---|---|---|
| `mmcg_semantic` | `symbol`, optional `top` (default 100, max 500) | SCIP definitions, references, implementations and type definitions with provenance, or `fallback_active: true` without an overlay. See [SCIP overlay](mmcg.md#optional-scip-semantic-overlay) |
| `mmcg_facts` | Optional `path` (default `.`), `top` (default 100, max 400) | `mastermind-facts/v1` annotations and relationships with provenance and limits. See [fact-ingestion SDK](../fact-ingestion-sdk.md#read-and-replace-datasets) |
| `mmcg_team_map` | `manifest` | A `mastermind-team/v1` graph over pinned local indexes, allowed by `MMCG_TEAM_MANIFEST` and `MMCG_TEAM_MANIFEST_SHA256`. See [team graph](../team-graph.md#use-through-mcp) |

### History, documentation and context

FTS queries quote plain hyphenated terms such as `cold-load` as phrases.
Explicit phrases, Boolean operators, column filters, NEAR and prefix markers
keep their FTS meaning. Zero matches do not mean there is no relevant record,
and the Markdown file stays the source of truth.

| Tool | Args | Returns |
|---|---|---|
| `mmcg_tasks` | `query`, optional `top` (default 10, max 50) | Ranked task specs (`.mastermind/tasks/<NNN>-<name>/spec.md`) with excerpts and live `freshness` |
| `mmcg_history` | `query`, optional `kind`, `top` (default 10, max 50), `document_graph` | Ranked project history. See [history search](#history-search) |
| `mmcg_docs` | `query`, optional `top` (default 10, max 50) | Markdown sections from the history corpus, root `README.md` and `docs/**/*.md`, with heading chains and line ranges. An older section parser reports `section_extractor_current: false` and withholds excerpts. Docs with detected secrets are skipped |
| `mmcg_project_profile` | Optional `query` (max 256 characters), `top` (default 12, max 32) | Sections and claim candidates from the root `CONTEXT.md`. See [project profile](#project-profile) |
| `mmcg_engrams` | Optional `paths`, `symbols`, `triggers` (32 selectors in total), `scope` (`project` by default, `all` or `personal`), `top` (default 8, max 32) | Active lessons accepted on this machine, read live from the lessons files, escaped and fenced, with the chosen entries' hashed anchors checked against the current files. Personal lessons only when `scope` asks for them. See [engram memory](engram.md) |
| `mmcg_context` | `since`, `role`, optional `paths`, `workflow`, `query`, `budget_tokens` (1,024-16,000, default 8,000) | A read-only packet. Explicit paths take priority over diff selectors for project lessons. Only the memory layer carries lessons and reports selectors and whole entries omitted. With no work selectors it returns no lessons. See [context packets](persona.md#context-packets) |
| `mmcg_profile` | Optional `paths` (max 64), `role`, `workflow`, `budget_tokens` (256-8,000, default from `init --profile-budget`, else 4,000) | The reviewed personal profile. See [profile access](persona.md#profile-access) |
| `mmcg_mining_submit` | `ticket_id` from the prompt hook, `candidates` (0-2 objects with `when`, `behavior`, `exception`, `evidence_kind`, `quote`) | Stages candidates that cite exact user prose. See [mining in the current task](persona.md#mining-in-the-current-task) |

#### History search

`mmcg_history`, `mastermind history <query>` and `mastermind query history`
search `CONTEXT.md`, `CONTEXT-archive-*.md`, task specs, executor reports,
audits, `.mastermind/releases/*.md`, task release notes, lessons and Markdown
under `docs/adr`, `docs/adrs`, `docs/decisions`, `adr`, `adrs` and
`.mastermind/decisions`.

| Field or input | Meaning |
|---|---|
| `kind: architecture_decision` | Exact filter for ADRs |
| `candidate` lessons | Unresolved signals, not active guidance |
| `indexed_total` | Exact for the admitted corpus. `skipped_artifacts` and `corpus_truncated` say what was left out |
| `secret_lines_redacted` | Title and excerpt lines replaced with `[secret-like text redacted]` by the [secret-looking text](engram.md#secret-looking-text) test |
| `freshness` | `fresh`, `stale`, `incomplete` (work cap), `snapshot_changed` or `unknown` |
| Limits | 1 MiB per artifact, 5,000 artifacts, 32 MiB in total |
| `document_graph` | A packet under `.mastermind/research`, checked live and reported apart from index freshness. It never changes `verification: unverified`. CLI form `--document-graph <path>` |

#### Project profile

| Output | Contract |
|---|---|
| Section excerpts | Headings with full-section line ranges. `excerpt_truncated` and `heading_truncated` mark shortened text |
| `claim_candidates` | Each entry under `## Decision log` needs one single-line `Decision` (up to 400 characters) and one `Status` (`active`, `draft`, `proposed`, `deprecated` or `superseded`). Candidates include citations, digests and `status: candidate` |
| `source_status`, `review_status` | The Markdown value, and `unknown` because nobody reviewed it here |
| Stale or incomplete extraction | All profile text is withheld. If `claim_candidates_omitted` is nonzero, run `mastermind context doctor` to find missing fields and overlong decisions in `CONTEXT.md`. Run `mastermind index .` after edits or an extractor upgrade |
| Secret-like or malformed decision entries | Extraction becomes incomplete |

## Bounded role briefs

`mmcg_brief` and `mastermind brief` share one builder. CLI JSON matches the
current stateful MCP `structuredContent` packet. Legacy MCP sizes its text-only
response separately. Paths and names are escaped as untrusted data, and
source bodies, signatures, literals and history excerpts are left out.

| Field | Content |
|---|---|
| `schema_version`, `repository_content_untrusted`, `role`, `freshness`, `baseline`, `scope`, `budget` | Packet identity and checks, with separate structural and history freshness |
| `changes` | Changed files and symbols |
| `engrams` | Optional standalone planner references. Each item has a lesson ID, the project lessons file path, the heading line and `status: "verified"` |
| `callers` | Up to eight changed-symbol seeds each, with seed count, collision count and edge precision |
| `api_crossings` | Changed seed, components, impacted symbol and minimum static depth |
| `tests` | Up to eight direct, transitive or same-component evidence records each |
| `disciplines` | Path classification counts and rule names, with no path samples |
| `history` | At most one quoted OR query with path, kind, rank and matched lexemes |
| `citations`, `omitted`, `limits`, `precision_notes` | `omitted` separates source limits, unsafe content and budget cuts. A null `total` with `source_limit_exact: false` is a lower bound |

| Cap | Value |
|---|---:|
| Changed files / changed symbols / API crossings | 100 / 100 / 50 |
| Planner lesson references / work selectors / anchor checks | 8 / 32 / 64 |
| Callers / seeds per caller | 100 / 8 |
| Tests / evidence per test | 50 / 8 |
| History citations / history terms | 10 / 8 |

| Role | Admission order |
|---|---|
| `planner` | changes, project lesson references, API crossings, callers, history, tests |
| `executor` | changes, API crossings, tests, callers, history |
| `auditor` | tests, API crossings, callers, changes, history |

Within changes, files and symbols each keep a prefix of their original order.
The builder trims the longer list first. On a tie it trims symbols, so the
last file survives when only one row fits. The role order still applies
between sections. A larger response budget cannot recover a source limit.

The budget estimate is `ceil(serialized MCP tool-result bytes / 4)`, counting
the JSON text and the structured copy. An incomplete change-file scope sets
`scope_incomplete_reason`.

Standalone planner briefs match changed paths and symbol names before budget
cuts. A project lesson must be active, accepted locally in its current form
and match a hashed anchor. All its hashed anchors must verify. A selector
alone cannot qualify it. The brief excludes personal lessons, lesson text
and anchor details. To read a referenced lesson, use `mmcg_engrams` with
the relevant paths or symbols and check the returned ID and anchor statuses.
See [Engram memory](engram.md) for review and revalidation.

`engrams.total` counts accepted matches before verification and result limits.
`omitted.engrams.source_limit` counts matches withheld by those checks and
limits. A null total means the scope or source was incomplete.
`precision_notes` reports incomplete selection, unavailable sources, group
caps, entries needing revalidation and skipped anchor checks when applicable.
`omitted.engrams.budget` counts whole verified references dropped to fit.
With no matches or omissions the brief leaves out both Engram fields.

| Failure | Meaning |
|---|---|
| `{"code":"budget_too_small","minimum_tokens":N}` | Even the empty packet does not fit |
| `invalid_arguments`, `invalid_ref`, `root_mismatch` | Bad input |
| `index_stale`, `schema_incompatible`, `snapshot_changed`, `index_busy` | Index state |
| `work_limit_exceeded`, `cancelled` | Budget or cancel |
