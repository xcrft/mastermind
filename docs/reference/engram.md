# Engram memory

Engram memory gives agents short, reviewed project lessons that are tied to
code. Each lesson names the symbols, line ranges and checks it is about. When
an agent reads it, mmcg hashes those places again, so a lesson about code that
has changed since is flagged before anyone follows it.

The Markdown files stay the source of truth. `mmcg.db` keeps a rebuildable
index of the project file, and the personal file is read live and never
copied into the index.

| Scope | File | Indexed in `mmcg.db` | Anchors |
|---|---|---|---|
| Project | `.mastermind/tasks/_lessons.md` | Yes, with project history | Hashed anchors and path selectors |
| Personal | `~/.mastermind/lessons.md` | No | Path selectors only |

`style.db` is not part of engram memory. The persona store describes a person,
and engram memory describes a project or a working habit the person wrote down
on purpose.

## Entry format

An engram is a `## lesson-<id>` entry in the lessons file, the same entry the
controller and reviewers already write. Engram memory reads these fields:

| Field | Required | Meaning |
|---|---|---|
| `Status` | Yes | Only `active` entries are served as guidance. `candidate`, `resolved` and `superseded` are counted, not served |
| `Kind` | Yes | What the lesson is about, for example `failure`, `fix`, `gotcha`, `sync_rule` or `decision` |
| `Reusable lesson` | Yes | The guidance text, at most 1,000 characters |
| `Anchors` | No | Code spans, separated by commas. See [anchors](#anchors) |
| `Triggers` | No | Code spans in the form `kind:value`, where kind is `check`, `error`, `command` or `tool` |
| `Strength` | No | Whole number from 1 to 100. Missing means 1 |
| `Last verified` | No | `YYYY-MM-DD` of the last time someone checked the lesson still holds |
| `Last seen`, `Created` | No | Written by the controller. Used for decay when `Last verified` is missing |

```markdown
## lesson-3f2a9c01d4e5b6a7

- **Created:** 2026-11-20
- **Last seen:** 2026-11-27
- **Occurrences:** 3
- **Status:** active
- **Task:** `042-rate-limiter`
- **Kind:** `sync_rule`
- **Anchors:** `src/limits.rs#L10-L24@0f1e2d3c4b5a6978`, `src/api.rs#rate_limit@8a7b6c5d4e3f2a10`, `docs/api/**`
- **Triggers:** `check:api-version`, `error:E0502`
- **Strength:** 4
- **Last verified:** 2026-11-27
- **Provenance:** planner review of the audit candidate
- **Evidence:** `.mastermind/tasks/042-rate-limiter/audit.json`
- **Supersedes:** none
- **Reusable lesson:** Bump the API version in `limits.rs`, `api.rs` and the docs together.
```

### Anchors

| Form | Example | Checked on read |
|---|---|---|
| Line range | `src/limits.rs#L10-L24@<hash>` | The lines are hashed again |
| One line | `src/limits.rs#L10@<hash>` | The line is hashed again |
| Symbol | `src/api.rs#rate_limit@<hash>` | The indexed symbol of that name in that file is hashed again |
| Path selector | `src/limits.rs`, `docs/api/**` | Not hashed. Only used to select the lesson |

`<hash>` is the first 16 hex digits of SHA-256 over the anchored lines, with
line endings normalised to LF and no trailing newline. `mastermind query
engram-anchor <path#fragment>` prints an anchor with its current hash, so
nobody computes it by hand. A symbol fragment that looks like `L<number>` is
read as a line range.

Each hashed anchor gets one status on read:

| Status | Meaning | Effect on the entry |
|---|---|---|
| `verified` | Hash matches the current file | Served normally |
| `changed` | File or symbol exists, hash differs | `needs_reverify`, score times 0.25 |
| `missing` | File, lines or symbol are gone | `needs_reverify`, score times 0.1 |
| `unchecked` | File could not be read within limits | Score times 0.75 |

Personal entries cannot carry hashed anchors, because a hash binds one
repository revision. They are counted as invalid and the entry keeps only its
selectors and triggers.

## Retrieval

A request selects lessons by paths, symbols and triggers. With no selection it
returns the strongest active lessons.

| Match | Weight |
|---|---|
| Trigger equal to a requested trigger | 3 |
| Symbol anchor named by a requested symbol | 3 |
| Hashed anchor in a requested path | 2 |
| Path selector covering a requested path | 1 |

The score is the match weight times the effective strength times the anchor
factor from the table above. Effective strength halves every 90 days since
`Last verified`, or `Last seen` and `Created` when it is missing. Ties sort by
entry id, so the same files and the same date give the same answer.

The read path is the CLI and MCP:

```bash
mastermind query engrams --path src/limits.rs --trigger check:api-version
mastermind query engram-anchor 'src/limits.rs#L10-L24'
```

The MCP tool is `mmcg_engrams`, with the same `paths`, `symbols`, `triggers`,
`scope` and `top` arguments. The `memory` layer of a [context
packet](persona.md#context-packets) carries up to 8 active project lessons for
the requested paths and the paths and symbols changed since `since`. It is
dropped for budget right after documentation. Personal lessons stay out of
context packets, because a packet can be handed to a native executor or
reviewer. The answer says whether the project index is
fresh. A stale index still answers, with `freshness` set, and `mastermind
index .` rebuilds it.

## Trust

Lesson text comes from the repository, from the controller and from people.
Engram memory treats all of it as untrusted data.

- An answer has `repository_content_untrusted: true` and `permission_effect: "none"`. A lesson never grants a permission or changes an acceptance criterion.
- An entry with a secret-looking value in any field is left out of the index and the answer, and counted in `omitted_secret`. Nothing is redacted in place, because a partly redacted secret is still a leak.
- Text fields are bounded and control characters are dropped.
- Only `active` entries are served. The controller writes `candidate` entries only, and a person or the planner review step makes them `active`.

## Writes

Agents read engrams and do not write them. The controller writes `candidate`
entries from mechanical events only, and never rewrites an entry after review.

| Event | Kind | Engram fields written |
|---|---|---|
| An audit finds drift or a broken contract | `audit_contract_failure` | `Triggers: check:audit` and path selectors for up to 8 files the audit named as unexpected or missing |
| `mastermind verification run` passes right after a failed attempt of the same check, and the worktree changed between the two runs | `check_failed_then_passed` | `Triggers: check:<id>` |
| A task runs out of iterations | `iteration_budget_exhausted` | none |

A check counts as failed only on a non-zero exit, so a timeout, a changed input
or a rerun on the same tree never produces a candidate. Only the check id,
attempt numbers, exit code and receipt path are written, never command output.
A file name becomes a selector only when it reads back as a plain path inside
the repository. Repeats fold into the same entry and refresh `Observed`,
`Last seen` and `Occurrences`. The engram fields are written once, so edits
made in review survive. A failure to record the candidate is reported as a
warning and never changes the verification result.

## Review

A person reviews project entries from the CLI. No MCP tool can make an entry
`active`. Agent proposals in the plan below follow the same rule. Whatever an
agent produces lands as `candidate`, and only a person makes it `active`.

```bash
mastermind query engram-anchor 'src/limits.rs#limit'
mastermind engram accept lesson-9c5e96a079fd6592
mastermind engram confirm lesson-9c5e96a079fd6592
```

| Command | Needs | Changes |
|---|---|---|
| `engram accept <id>` | A `candidate` whose `Reusable lesson` has been written | `Status: active`, `Last verified` today |
| `engram reject <id>` | A `candidate` | `Status: resolved`. A pending lesson becomes `rejected in review on <date>` |
| `engram confirm <id>` | An `active` entry | `Strength` up by one, at most 100, and `Last verified` today |

`accept` and `confirm` refuse an entry with a changed or missing hashed
anchor, so the anchor has to be written again first. An entry the reader
would skip, including one with a secret-looking value, is never edited. Every
other byte of the file stays as it was, and the edit is parsed back before it
is written. The personal file is edited by its owner.

## Delivery plan

Each slice is its own set of commits with its own tests. Slice 1, the
context layer of slice 2, the candidate writes of slice 3 and the review
commands of slice 4 are what this page describes above. The rest is planned.

| Slice | Scope | Tests protect |
|---|---|---|
| 1. Format, anchors and read path | Entry parser, anchor hashing and verification, index tables rebuilt with project history, personal file reader, `query engrams`, `query engram-anchor`, `mmcg_engrams` | Changed and missing anchors are flagged and ranked down, candidates and secrets are never served, personal hashed anchors are refused, index rebuild matches the Markdown |
| 2. Delivery | A `memory` layer in `mmcg_context` selected by the changed paths and symbols, then a bounded memory section in `mmcg_brief` | The layer is left out on a stale history index and does not take the person budget |
| 3. Mechanical writes | A candidate when a declared check fails and then passes after a change, with a `check:<id>` trigger, plus a trigger and path selectors on audit candidates. Still planned: selectors for the files changed between the two check runs | One candidate per check and task, a rerun on the same tree records nothing, unsafe file names never become anchors |
| 4. Proposals and review | CLI-only `engram accept`, `reject` and `confirm` for people. Still planned: `mmcg_engram_propose` for agents (a verified anchor, a 20 to 600 character lesson, a daily budget), which also needs a decision on which agents may call a writing tool | Review refuses pending lessons, stale anchors and secret-bearing entries and keeps every other byte. Proposals will need a verified anchor and a budget |
| 5. Evaluation | Replay fixtures for precision at k, stale-anchor mutation and a poisoned entry, then a model A/B on repeat failures and tokens per accepted task | The poisoned entry is never served as verified |
