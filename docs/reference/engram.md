# Engram memory

Engram memory gives agents short, reviewed project lessons that are tied to
code. Each lesson names the symbols, line ranges and checks it is about. When
an agent reads it, mmcg hashes those places again, so a lesson about code that
has changed since is flagged before anyone follows it.

The Markdown files are the only copy. Both files are read again on every
request, so a lesson deleted or edited since the last `mastermind index` is
never served from an old copy. `mmcg.db` only says which repository root to
read and holds the symbols that symbol anchors are checked against.

| Scope | File | Anchors | Served by default |
|---|---|---|---|
| Project | `.mastermind/tasks/_lessons.md`, at most 1 MiB | Hashed anchors and path selectors | Yes |
| Personal | `~/.mastermind/lessons.md`, at most 256 KiB | Path selectors only | CLI yes, MCP only when asked |

The lessons writer keeps a lock file, `.mastermind/tasks/_lessons.md.lock`,
beside the project file. It is local state like the rest of `.mastermind/`,
which `mastermind init` keeps out of git, and it is never read as a task or a
lesson.

`style.db` is not part of engram memory. The persona store describes a person,
and engram memory describes a project or a working habit the person wrote down
on purpose.

## Entry format

An engram is a `## lesson-<id>` entry in the lessons file, the same entry the
controller and reviewers already write. Engram memory reads these fields:

| Field | Required | Meaning |
|---|---|---|
| `Status` | Yes | Only `active` entries are served as guidance. `candidate`, `resolved` and `superseded` are counted, not served |
| `Accepted hash` | Project entries | Written by `engram accept`. A project entry is served only while this matches its current text. See [acceptance](#acceptance) |
| `Accepted by` | No | The reviewer's name, written by `engram accept` |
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
- **Accepted hash:** 7b8b167949249e2677462fcaa0aa60be279e03b49c4d5770ac0905b559cd21e0
- **Accepted by:** `Alina Glumova`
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

Each hashed anchor gets one status on read. Only the status leaves mmcg. The
current hash of a file is never part of an answer, so an anchor cannot be used
to learn the hash of a file such as `.env`.

| Status | Meaning | Effect on the entry |
|---|---|---|
| `verified` | Hash matches the current file | Served normally |
| `changed` | File or symbol exists, hash differs | `needs_reverify`, score times 0.25 |
| `missing` | File, lines or symbol are gone | `needs_reverify`, score times 0.1 |
| `unchecked` | File could not be read within limits, or the request used up its check budget | Score times 0.75 |

Personal entries cannot carry hashed anchors, because a hash binds one
repository revision. They are counted as invalid and the entry keeps only its
selectors and triggers.

## Acceptance

`engram accept` binds a project entry to its text. It writes `Accepted hash`,
the SHA-256 of the entry's id, `Kind`, `Reusable lesson` (with whitespace
collapsed), `Anchors` and `Triggers`. `Status`, `Strength` and the dates are
not part of it, so `engram confirm` keeps the acceptance.

A project entry is served only when it is `active` and its `Accepted hash`
matches. An entry typed as `active` by hand, or an accepted entry whose
lesson, anchors or triggers were edited later, is counted in `unaccepted` and
not served until a person runs `engram accept` on it again. The hash is not a
signature. It stops edits that skip review, and anyone who can write the file
and run mmcg can still accept an entry. Personal entries are the owner's own
file and need no hash.

## Retrieval

A request selects lessons by paths, symbols and triggers. With no selection it
returns the strongest active lessons.

| Match | Weight |
|---|---|
| Trigger equal to a requested trigger | 3 |
| Symbol anchor named by a requested symbol | 3 |
| Hashed anchor in a requested path | 2 |
| Path selector covering a requested path | 1 |
| Only a broad selector such as `**` or `*.rs` | 0.25, once per entry |

A selector is broad when its first path segment has a glob character. A broad
match counts once however many paths were asked about, so a weak lesson about
the exact file ranks above a strong lesson that matches everything.

Ranking runs in this order:

1. Each matching entry gets a base score, the match weight times
   `1 + ln(1 + effective strength)`. Effective strength halves every 90 days
   since `Last verified`, or `Last seen` and `Created` when it is missing. The
   logarithm keeps `Strength: 100` at about three times `Strength: 1`.
2. Entries are taken by base score until `top` are chosen. At most 2 chosen
   entries share one `Task`, and at most 2 share one path selector. The rest
   are counted in `capped`.
3. Hashed anchors are checked only for the chosen entries, at most 64 per
   request. Anchors past the budget are `unchecked` and counted in
   `anchor_checks_skipped`.
4. The final score is the base score times the worst anchor factor.

Ties sort by entry id, so the same files and the same date give the same
answer.

The read path is the CLI and MCP:

```bash
mastermind query engrams --path src/limits.rs --trigger check:api-version
mastermind query engram-anchor 'src/limits.rs#L10-L24'
```

The MCP tool is `mmcg_engrams`, with the same `paths`, `symbols`, `triggers`,
`scope` and `top` arguments. Its `scope` defaults to `project`. Personal
lessons are the user's own notes, so an MCP client gets them only when it asks
for `personal` or `all`. The CLI `query engrams` defaults to `all`.

The `memory` layer of a [context packet](persona.md#context-packets) carries
up to 8 accepted project lessons for the requested paths and the paths and
symbols changed since `since`. It is dropped for budget right after
documentation. Personal lessons stay out of context packets, because a packet
can be handed to a native executor or reviewer. In the packet each lesson is
`lesson_fenced` instead of `lesson`:

```text
<engram-lesson id="lesson-3f2a9c01d4e5b6a7" fence="9b1e0c7d2a4f6e83">
Bump the API version in `limits.rs`, `api.rs` and the docs together.
</engram-lesson fence="9b1e0c7d2a4f6e83">
```

`&`, `<`, `>` and `"` in the lesson are escaped and control characters become
spaces, so the text cannot close its fence or open markup of its own. The
fence value is derived from the id and the text, so one lesson's closing tag
never matches another's, and the same lesson gives the same packet.

## Trust

Lesson text comes from the repository, from the controller and from people.
Engram memory treats all of it as untrusted data.

- An answer has `repository_content_untrusted: true` and `permission_effect: "none"`. A lesson never grants a permission or changes an acceptance criterion.
- An entry with a secret-looking value in any field is left out of the answer and counted in `omitted_secret`. The same check runs when the file is parsed and again on the text about to be served. It covers key and token patterns, `token:`, `password=` and similar assignments with a real value, `user:password@` in a URL, PEM blocks and long base64 runs. Nothing is redacted in place, because a partly redacted secret is still a leak.
- Text fields are bounded and control characters are dropped.
- Only `active` entries are served, and a project entry only while its `Accepted hash` matches. The controller writes `candidate` entries only.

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
| `engram accept <id> [--by <name>]` | A `candidate` whose `Reusable lesson` has been written, or an `active` entry whose text no longer matches its `Accepted hash` | `Status: active`, `Last verified` today, `Accepted hash`, `Accepted by` |
| `engram reject <id>` | A `candidate` | `Status: resolved`. A pending lesson becomes `rejected in review on <date>` |
| `engram confirm <id>` | An accepted `active` entry | `Strength` up by one, at most 100, and `Last verified` today |

`accept` and `confirm` print the entry on a terminal and ask before they
write. Without a terminal they refuse with `engram_review_needs_terminal`,
unless `--assume-reviewed` says a person already read the entry. Use the flag
only in a script a person runs after reading it. `--by` sets `Accepted by`,
and it defaults to `git config user.name`. `reject` serves nothing, so it
needs neither.

`accept` and `confirm` refuse an entry with a changed or missing hashed
anchor, so the anchor has to be written again first. They also refuse an
anchor they could not check, such as a symbol anchor with no index. An entry the reader
would skip, including one with a secret-looking value, is never edited. Every
other byte of the file stays as it was, and the edit is parsed back before it
is written. The personal file is edited by its owner.

## Delivery plan

Each slice is its own set of commits with its own tests. Slice 1, the
context layer of slice 2, the candidate writes of slice 3 and the review
commands of slice 4 are what this page describes above. The rest is planned.

| Slice | Scope | Tests protect |
|---|---|---|
| 1. Format, anchors and read path | Entry parser, anchor hashing and verification, live reads of both files, `query engrams`, `query engram-anchor`, `mmcg_engrams` | Changed and missing anchors are flagged and ranked down, candidates, unaccepted entries and secrets are never served, personal hashed anchors are refused, a deleted lesson is gone on the next read |
| 2. Delivery | A fenced `memory` layer in `mmcg_context` selected by the changed paths and symbols, then a bounded memory section in `mmcg_brief` | Lesson text cannot close its fence, and the layer does not take the person budget |
| 3. Mechanical writes | A candidate when a declared check fails and then passes after a change, with a `check:<id>` trigger, plus a trigger and path selectors on audit candidates. Still planned: selectors for the files changed between the two check runs | One candidate per check and task, a rerun on the same tree records nothing, unsafe file names never become anchors |
| 4. Proposals and review | CLI-only `engram accept`, `reject` and `confirm` for people, with a terminal question and an acceptance hash. Still planned: `mmcg_engram_propose` for agents (a verified anchor, a 20 to 600 character lesson, a daily budget), which also needs a decision on which agents may call a writing tool | Review refuses pending lessons, stale anchors and secret-bearing entries and keeps every other byte. Proposals will need a verified anchor and a budget |
| 5. Evaluation | Replay fixtures for precision at k, stale-anchor mutation and a poisoned entry, then a model A/B on repeat failures and tokens per accepted task | The poisoned entry is never served as verified |
