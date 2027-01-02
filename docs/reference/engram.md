# Engram memory

An engram is a project lesson tied to code. It can name symbols, line ranges
and checks. When you retrieve it, Mastermind checks those references again
and flags changes that could make the lesson stale.

Edit the Markdown file to update or remove a lesson. Mastermind reads it on
each request. It uses `mmcg.db` to find the project root and look up symbols.

| Scope | File | Anchors | Served by default |
|---|---|---|---|
| Project | `.mastermind/tasks/_lessons.md`, at most 1 MiB | Hashed anchors and path selectors | Yes |
| Personal | `~/.mastermind/lessons.md`, at most 256 KiB | Path selectors only | CLI yes, MCP only when asked |

The personal file is trusted local state. It lives in the user's home, only
its owner writes it, and an `active` personal entry is served with no
acceptance step. A project entry comes from the repository, which anyone with
push access can change, so it is served only after a local
[acceptance](#acceptance).

The lessons writer keeps a lock file, `.mastermind/tasks/_lessons.md.lock`,
beside the project file. It is local state like the rest of `.mastermind/`,
which `mastermind init` keeps out of git, and it is never read as a task or a
lesson. Controller writers carry local provenance after publishing the new
file and before releasing this lock, so another writer cannot read the new
lesson before its provenance is ready.

`style.db` is not part of engram memory. The persona store describes a person,
and engram memory describes a project or a working habit the person wrote down
on purpose.

## Entry format

An engram is a `## lesson-<id>` entry in the lessons file, the same entry the
controller and reviewers already write. Engram memory reads these fields:

| Field | Required | Meaning |
|---|---|---|
| `Status` | Yes | Only `active` entries are served as guidance. `candidate`, `resolved` and `superseded` are counted, not served |
| `Accepted by` | No | The reviewer's name, written by `engram accept`. It is a name, not proof of who ran the command |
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
- **Accepted by:** `Alina Glumova`
- **Provenance:** planner review of the audit candidate
- **Evidence:** `.mastermind/tasks/042-rate-limiter/audit.json`
- **Supersedes:** none
- **Reusable lesson:** Bump the API version in `limits.rs`, `api.rs` and the docs together.
```

The reader counts Unicode characters after collapsing whitespace and removing
control characters. It refuses a lesson over 1,000 characters whole. The
`engram lesson` command has a separate 600-character input limit.

`mastermind doctor` checks the project lessons file without changing it or
creating review credentials. Its `project lessons` check reports invalid
entries, withheld secret-like entries, invalid anchors and truncation. It shows
at most eight safe entry IDs, heading line numbers and reasons. More details
are counted as omitted. Missing lessons are allowed. Unreadable, oversized,
invalid UTF-8 and symlinked files produce a warning.

Review commands report the invalid field and reason. For an oversized lesson,
the error includes its normalized character count and the 1,000-character
limit. Edit that field in `.mastermind/tasks/_lessons.md`, rerun doctor, then
review the repaired entry. Diagnostics do not print field values or secret-like
headings. Repairing text does not restore local acceptance or controller
provenance.

### Anchors

| Form | Example | Checked on read |
|---|---|---|
| Line range | `src/limits.rs#L10-L24@<hash>` | The lines are hashed again |
| One line | `src/limits.rs#L10@<hash>` | The line is hashed again |
| Symbol | `src/api.rs#rate_limit@<hash>` | The indexed symbol of that name in that file is hashed again |
| Path selector | `src/limits.rs`, `docs/api/**` | Not hashed. Only used to select the lesson |

`<hash>` is the first 16 hex digits of SHA-256 over the anchored lines, with
line endings normalised to LF and no trailing newline. `mastermind engram
anchor <id> <path#fragment>` hashes the target and writes the anchor into the
entry, so nobody computes the hash by hand. It prints the target and the
status, never the hash. An `active` entry needs `engram accept` again after a
new anchor. A symbol fragment that looks like `L<number>` is read as a line
range.

Each hashed anchor gets one status on read. Only the status leaves mmcg. The
current hash of a file is never part of an answer.

A hashed anchor may point at any text file the repository keeps, source,
documentation or configuration, and never at a secret. Otherwise the anchor
status would confirm or refute a guess at one line of the file. Two checks
refuse a target, and both come before any hash is compared:

- By name, a secret path. The secret paths are the ones mmcg already refuses
  to read: any path segment `.git`, a `.env` file in any spelling, key and
  keystore files, SSH keys, the secret files the permission lint knows, and a
  path that itself looks like a secret. An entry that carries such an anchor
  is invalid as a whole and never served or accepted, and the anchor checker
  never opens the file.
- By the file, when it is read. A file the repository's own ignore rules
  leave out, applied as the indexer applies them so a tracked file still
  counts, is refused before it is opened. A file that is not UTF-8 text,
  holds a NUL, or has any line that looks like a secret is refused whole.
  So is a path not spelled exactly as the names on disk. On a file system
  that ignores case or Unicode normalisation, as macOS and Windows do by
  default, `SRC/Limits.rs` opens `src/limits.rs`, and that spelling would
  slip past the ignore rules and count against a different cap. Secret
  paths are matched without regard to ASCII case.

For `.py` anchors, Engram parses the whole file to check these matches.

- A token key can be parser code, as in `token = self._curr` or
  `tokens: list[TokenType] | None = None`. Engram checks the assignment,
  argument or parameter, including the full value or default.
- A function can declare `api_key` as `str`, `str | None` or `Optional[str]`,
  with no default or with `None`, and forward it as `api_key=api_key` in its
  own body. An inline guard such as `if not api_key: return` must have a
  single bare return. The function's syntax tree must fit in 2,048 nodes.
  Engram also recognises `api_key = api_key or os.getenv('API_KEY')`
  with one or two lookups joined by `or`. The right side must fit in 256 bytes.
  Each lookup needs a plain `import os` at module level and one argument,
  either `'API_KEY'` or a name like `'PROVIDER_API_KEY'`. The prefix must start
  with an uppercase ASCII letter and contain only uppercase ASCII letters,
  digits and underscores. The call must use the exact spelling above, without
  extra spaces. Double quotes also work. Elsewhere in the file, `os.getenv`
  and `os.environ.get` must also take one plain uppercase name, such as
  `'MODE'`, without a default or a trailing fallback. Shadowing `os`, using
  `os.environ.get` for `api_key` or writing another value to `api_key`
  still causes refusal.
- The Base64 check can flag a character pool. Engram allows the exact ASCII
  sequence `0–9`, then `A–Z`, then `a–z` as the entire single- or double-quoted
  value of a plain module-level assignment to `CHAR_POOL` or `RANDSTR_CHAR_POOL`.
  String prefixes, concatenation and nested assignments still fail.

Every match needs its own syntax check. More than 128 matches in total, a
parse error, a syntax budget limit or any other secret signal refuses the
whole file. URL paths, other Base64 runs and spaced Base64 still go through
the usual checks. These exceptions do not apply to lesson text, history or other
file types.

`engram anchor` refuses either target with `engram_anchor_path_refused`. On
read such an anchor is `unchecked`, and the gate fails it with
`anchor_path_refused`. The answer is the same whatever the file's other lines
are, so it says only that the file is refused. A file that is committed, not
ignored and holds a credential in a form that does not look like a secret,
such as a `.pgpass` line, can still be anchored. Anyone who can write a
lesson in the repository can already read such a file.

| Status | Meaning | Effect on the entry |
|---|---|---|
| `verified` | Hash matches the current file | Served normally |
| `changed` | File or symbol exists, hash differs | `needs_reverify`, score times 0.25 |
| `missing` | File, lines or symbol are gone | `needs_reverify`, score times 0.1 |
| `unchecked` | File could not be read within limits, or the request used up its check budget | `needs_reverify`, score times 0.75 |

Personal entries cannot carry hashed anchors, because a hash binds one
repository revision. They are counted as invalid and the entry keeps only its
selectors and triggers.

## Acceptance

`engram accept` and `engram confirm` record a project entry as accepted on
this machine. The record is an empty file named after the entry's acceptance
hash in `~/.mastermind/engram-accepted/`, a directory only the user can read
(mode 0700 on Unix). Nothing else writes there.

The store is in the home directory and not in the repository on purpose. A
repository author controls every byte of the lessons file, so any proof of
review kept in the file can be committed with the lesson. A file in the
reviewer's home cannot. The store is keyed by hash alone, so an acceptance
holds when the repository is cloned again or moved, and it holds for the
same text in any repository on this machine. A second machine needs its own
`engram accept`.

The acceptance hash is SHA-256 over the entry's id, `Status`, `Kind`,
`Reusable lesson`, `Task`, `Anchors` and `Triggers` (each list sorted),
`Strength`, `Created`, `Last seen`, `Last verified` and `Accepted by`.

A project entry is served only when it is `active` and its current hash is in
the local store. An entry typed as `active` by hand, an entry committed as
`active` by someone else, and an accepted entry with any of those fields
edited later are all counted in `unaccepted` and not served until it is
accepted on this machine, by a person with `engram accept` or by the gate in
[automatic acceptance](#automatic-acceptance). `engram confirm` changes `Strength`
and `Last verified`, so it records the new hash and forgets the old one.
Fields the hash does not name, such as `Provenance` and `Evidence`, can change
without breaking the acceptance. Personal entries need no acceptance.

The store says that `engram accept` ran as this user. It does not prove that
a person read the entry. See [review](#review) for what the terminal question
does and does not stop.

## Retrieval

Use `mastermind query engrams` or `mmcg_engrams` to select lessons by path,
symbol or trigger. Without selectors these direct queries search all eligible
entries in the requested scope. Automatic delivery in context and planner
briefs requires at least one usable path or symbol.

| Match | Weight |
|---|---|
| Trigger equal to a requested trigger | 3 |
| Symbol anchor named by a requested symbol | 3 |
| Hashed anchor in a requested path | 2 |
| Path selector covering a requested path | 1 |
| Only a broad selector such as `**`, `src/**` or `src/f?.rs` | 0.25, once per entry |

A selector is broad when it has any glob character (`*`, `?`, `[` or `{`).
A broad match contributes its weight once per entry, regardless of how many
requested paths it covers.

1. Rank eligible matches by their base score, the match weight times
   `1 + ln(1 + effective strength)`. Strength halves every 90 days since
   the latest of `Last verified`, `Last seen` and `Created`.
2. Check hashes in that order. Give the first slots to entries with at least
   one matching hashed anchor and all hashes verified. A hash on a different
   file cannot promote a match through `**`. In an unfiltered query every
   hashed anchor is in scope. Stop when these entries fill `top`.
   Each request checks at most 64 distinct hashed anchors. Repeated
   anchors reuse the same result. Further checks return `unchecked`.
3. Fill any remaining slots by base score times the worst anchor factor.
   This includes entries with only selectors or triggers. They carry no hash
   to recheck. Inspect the anchors before relying on a lesson. A false
   `needs_reverify` flag alone does not establish that a hash matched.
4. In both passes at most two returned entries can share a group. A full
   group blocks admission and increments `capped`. The group keys include
   the task within its scope, matched triggers and symbols, files matched by
   hash and requested paths matched by selector. Without a task, the entry's
   set of triggers and anchor paths takes its place. In this set, globs with
   the same literal directory prefix share a key such as `src/**`.

Ties sort by scope and entry ID. `anchor_checks_skipped` counts checks
omitted for budget in returned lessons. A changed or missing anchor can
still appear with `needs_reverify` when there is room.

```bash
mastermind query engrams --path src/limits.rs --trigger check:api-version
```

The MCP tool is `mmcg_engrams`, with the same `paths`, `symbols`, `triggers`,
`scope` and `top` arguments. Its `scope` defaults to `project`. Personal
lessons are the user's own notes, so an MCP client gets them only when it asks
for `personal` or `all`. The CLI `query engrams` defaults to `all`.

A standalone [planner brief](mcp.md#bounded-role-briefs) can include
references to locally accepted project lessons. A hashed anchor must match
a changed path or symbol and every hash must verify. Each reference gives
the ID, the project lessons file and line, and the verification status.
Use the changed path or symbol in `mmcg_engrams` with `scope: project` and
match the ID in its response to read the lesson. Recheck the match if the
files have changed. The brief's precision notes count matches excluded for
rechecking and anchor checks skipped during selection. Its budget omissions
count references removed to fit the final response.

The [context packet](persona.md#context-packets) carries up to eight accepted
project lessons in `memory`. Explicit paths have first claim on the 32
selectors. Changed paths and symbols share the remaining slots. An empty
selection leaves memory out. When the packet is too large, it drops whole
lessons starting at the end of the ranking. The nested code brief skips
this lookup. Personal lessons stay out of both delivery paths.

Direct queries and context previews retain the fenced text for inspection.
For `run-task --exec`, entries with `needs_reverify: true` keep their ID,
source and anchor checks but lose the entire `fenced` field before delivery.
Read the diagnostic entry and check the changed, missing or unchecked anchor
before relying on it. Other entries carry the text once. This includes
manually accepted selectors, which do not prove a hash match.

```text
<engram-lesson id="lesson-3f2a9c01d4e5b6a7" fence="9b1e0c7d2a4f6e83">
kind: sync_rule
task: 042-rate-limiter
triggers: check:api-version, error:E0502
anchors: src/limits.rs#L10-L24@0f1e2d3c4b5a6978, src/api.rs#rate_limit@8a7b6c5d4e3f2a10, docs/api/**
lesson: Bump the API version in `limits.rs`, `api.rs` and the docs together.
</engram-lesson fence="9b1e0c7d2a4f6e83">
```

Every free-text field, inside the fence and in the loose fields of
`query engrams` and `mmcg_engrams`, gets the same treatment. `&`, `<`, `>` and
`"` are escaped and control characters become spaces. Characters that could
fake a tag or hide text are removed: zero-width characters (U+200B to U+200F,
U+2060 to U+2069, U+FEFF, U+00AD), bidirectional controls (U+202A to U+202E,
U+061C), tag characters (U+E0000 to U+E007F) and angle brackets that look like
`<` or `>` (U+FF1C, U+FF1E, U+FE64, U+FE65, U+2039, U+203A, U+2329, U+232A,
U+27E8, U+27E9, U+3008, U+3009, U+276C to U+2771). The text cannot close its
fence or open markup of its own. The fence value is derived from the id and
the fenced text, so one lesson's closing tag never matches another's, and the
same lesson gives the same packet.

## Trust

Lesson text comes from the repository, from the controller and from people.
Engram memory treats all of it as untrusted data.

- An answer has `repository_content_untrusted: true` and `permission_effect: "none"`. A lesson never grants a permission or changes an acceptance criterion.
- An entry with a secret-looking value in any field is left out of the answer and counted in `omitted_secret`. The same check runs when the file is parsed and again on the text about to be served. Nothing is redacted in place, because a partly redacted secret is still a leak. The check is listed under [secret-looking text](#secret-looking-text).
- Text fields are bounded and control characters are dropped.
- Only `active` entries are served, and a project entry only while its hash is in the local acceptance store. The controller writes `candidate` entries only.

### Secret-looking text

The same test guards lesson text and the titles and excerpt lines of
`query history`. It is a heuristic. It catches these shapes and misses others:

- A known token prefix at the start of a word: `sk-`, `sk_live_`, `sk_test_`, `rk_live_`, `ghp_`, `gho_`, `ghs_`, `ghu_`, `ghr_`, `github_pat_`, `glpat-`, `xoxa-`, `xoxb-`, `xoxp-`, `AKIA`, `AIza`, `eyJ`, and `npm_`, `pypi-`, `hf_` or `dop_v1_` followed by at least 16 more characters.
- `password=` or `secret=` anywhere, an AWS access key, a bearer `Authorization` header, and a PEM private key block.
- PEM armour in any spelling, `BEGIN` or `END` between runs of three or more dashes, as in `--- BEGIN RSA KEY ---`.
- A key followed by `:`, `=` or `is` and a value. The keys are `token`, `secret`, `password`, `passwd`, `passphrase`, `apikey`, `api_key`, `api-key`, `api key`, `access key`, `secret key` and `private key`, also inside a longer name such as `SECRET_ACCESS_KEY` or `db_password`. The value counts when it looks generated (6 or more characters with letters and digits or symbols, or mixed case, or 16 or more hex digits), or when it is a plain word of 6 or more characters that ends the clause, as in `the password is swordfish.`. A placeholder such as `<token>` or `${DB_PASSWORD}` is not a value. A plain word followed by more prose is not one either, so `password: at least 12 characters` and `Never log the secret: always mask it` pass. A word that describes a state, such as `required`, `invalid`, `expired`, `stored` or `masked`, does not count when it ends the clause.
- A nonempty string default for Python’s `os.getenv` when the destination or environment name ends in a credential name from the list above. The name must stand alone or follow a separator. For example, `DEPLOY_TOKEN` qualifies and `TOKEN_COUNT` does not. The second positional argument, `default=` and an `or` fallback after the call count. An absent default, `None`, an empty string or an unresolved variable does not trigger this rule. Other secret checks still apply.
- `user:password@` in a URL.
- A run of 40 or more base64 characters with upper and lower case and either a digit or `+`, or letters whose case looks random. Hex digests and paths with a `/` every few characters do not count.
- The same base64 split by spaces into 3 or more groups of 4 or more characters, most of them looking generated.

Engram checks the whole anchor file. It checks each lesson field and each
history excerpt line separately. Keep the import, assignments and call
together when checking an example. An alias or variable defined on another
excerpt line is invisible to this check.

The direct `os.getenv` check also runs on prose and incomplete code. A
capitalized label before a colon can look like an annotated assignment, so
Engram also checks the name after that label. A separate Python syntax check
follows `import os as env`, `from os import getenv` with or without `as` and
simple assignments such as `read = env.getenv`. The check tracks names in
source order. An annotation without a value preserves the binding. Assigning
a new function to `env.getenv` changes future lookups through the module.
A reference saved before the assignment still points to the original function.
The direct text check remains independent of these bindings.

The syntax check also scans inline code in Markdown. It recognizes
adjacent strings, `+` concatenation, simple constant f-strings, positional
`{}` and `%s` formatting, and literal alternatives in conditional and `or`
defaults. For example, `read("API_" + "KEY") or "example"` is refused if
`read` names `os.getenv`.

The destination can be a dictionary key or the final single index of an
assignment target. Engram refuses both `{"token": os.getenv("FIELD", "sample")}`
and `cfg["db"]["password"] = os.getenv("FIELD", "sample")`. The lookup must
supply the value. A call in the key, in a different pair or inside a wrapper
does not inherit that destination. Multiple indices and slices do not count.

The environment name or fallback can also be a local variable, as in
`name = "API_KEY"; os.getenv(name, "sample")`. The syntax check remembers
up to 256 names assigned a nonempty string in the same straight-line block.
It keeps only whether each string matches a credential name. It drops a
name on reassignment or shadowing and clears these facts at block boundaries,
on deletion and on wildcard imports. It does not substitute variables into
other expressions, follow variable chains or merge branches.

For an ordinary assignment, the check reads the value first and processes
the targets from left to right. In a comprehension, the first iterable uses
the surrounding scope. Loop variables shadow outer names only inside the
comprehension. Class-local strings are unavailable inside a comprehension
body.

Generator bodies and filters can run later, so the check ignores local
string values there. If a generator can write a name through `:=`, Engram
also stops using that name as a local string in the enclosing scope, even
after a fresh assignment. It cannot tell when the generator will run.
If more than 256 different names can receive deferred writes, Engram stops
using local strings in that scope. Direct calls, aliases and mapping
destinations still get checked.

The call must close within 16 KiB after the function name. The syntax check
also limits each assigned string expression, dictionary key and subscript
target to 16 KiB. It covers up to 4 MiB, traverses up to 64 levels and tries
up to 128 inline examples in prose. Syntax errors elsewhere do not invalidate
a complete match. Parser limits, incomplete examples, complex formatting, runtime
values, changes to module attributes in other scopes and control flow can
hide a default. Engram does not follow aliases into other files.
Engram never runs the Python code or reads the environment.

`query history` replaces each matching title or excerpt line with
`[secret-like text redacted]` and reports the number in
`secret_lines_redacted`. Lesson entries are never redacted in place. They are
left out whole.

## Writes

The controller creates `candidate` entries from observed events. A separate
review decides whether the observation supports a reusable lesson.

| Event | Kind | Engram fields written |
|---|---|---|
| An audit finds drift or a broken contract | `audit_contract_failure` | `Triggers: check:audit` and path selectors for up to 8 files the audit named as unexpected or missing |
| `mastermind verification run` passes right after a failed attempt of the same check, and the worktree changed between the two runs | `check_failed_then_passed` | `Triggers: check:<id>` and a path selector for a single eligible file in the declared scope |
| A task runs out of iterations | `iteration_budget_exhausted` | none |

Only a non-zero exit counts as a failure. A timeout, changed input during
the run or a repeat on the same tree cannot produce this transition.
The observation records check and receipt details without command output.

The candidate can name a single file declared in `touches` or `creates`.
Both attempts must have the same repository identity, spec path and spec
contents. Otherwise the candidate keeps only the trigger. The same applies
to multiple paths, deletions, globs, missing files and unsafe paths.
A passing run after a change does not establish which edit fixed the check.

Repeats fold into the same entry and refresh `Observed`,
`Last seen` and `Occurrences`. The engram fields are written once, so edits
made in review survive. A failure to record the candidate is reported as a
warning and never changes the verification result.

## Review

Review project entries from the CLI. Only a person using `engram accept`
or the [automatic acceptance](#automatic-acceptance) gate can activate an
entry. A candidate's suggested file supplies no review or hash. Inspect
the change and check result first. If they support a reusable lesson,
write it with `engram lesson` and anchor the relevant lines or symbol
before requesting automatic review. A human can also review it directly.
Anchoring the suggested file replaces its redundant selector on a locally
recorded check candidate. Selectors on active or manually edited entries
are preserved.

```bash
mastermind engram lesson lesson-9c5e96a079fd6592 'Check both bounds when changing the limit.'
mastermind engram anchor lesson-9c5e96a079fd6592 'src/limits.rs#limit'
mastermind engram accept lesson-9c5e96a079fd6592
mastermind engram confirm lesson-9c5e96a079fd6592
```

| Command | Needs | Changes |
|---|---|---|
| `engram lesson <id> <text>` | A `candidate`, and one line of at most 600 characters that is not pending and does not look like a secret | Sets `Reusable lesson`, keeping the entry's local provenance |
| `engram anchor <id> <path#fragment>` | A `candidate` or `active` entry with fewer than the maximum anchors, and a target in a text file that is not refused, see [anchors](#anchors) | Adds the hashed anchor to `Anchors`. Prints the target and status, not the hash |
| `engram review-packet <id>` | A project entry | Prints the JSON packet and failed gate checks. Only an eligible entry gets a single-use nonce and sealed token in the local store |
| `engram accept <id> --auto --verdict <file>` | A `candidate` created by this machine's controller that passes every gate check, and an `accept` verdict carrying an unspent token for its review hash | `Status: active`, `Last verified` today, `Accepted by: auto-review engram-auto-v2`, and the hash in the local store. Prints the outcome as JSON and exits 1 when refused |
| `engram accept <id> [--by <name>]` | A `candidate` whose `Reusable lesson` has been written, or an `active` entry that is not accepted on this machine | `Status: active`, `Last verified` today, `Accepted by`, and the hash in the local store |
| `engram reject <id>` | A `candidate` | `Status: resolved`. A pending lesson becomes `rejected in review on <date>` |
| `engram confirm <id>` | An `active` entry accepted on this machine | `Strength` up by one, at most 100, `Last verified` today, and the new hash in the local store |

`accept` and `confirm` print the entry on a terminal and ask before they
write. Without a terminal they refuse with `engram_review_needs_terminal`.
The answer applies to the entry that was displayed. Accept and confirm compare
its content binding under the lessons lock before recording acceptance. A
changed entry fails with `engram_review_changed`. Read it again and repeat the
review. Changes to other entries do not invalidate this approval.

No flag skips the question. A lesson is accepted with no person through
[automatic acceptance](#automatic-acceptance) only. `reject` serves nothing,
so it needs no terminal.

The terminal question is not a check that a person is there. It stops a
script or a tool call that runs the command by accident. An agent with a
shell can open a pseudo-terminal and answer the question, and nothing in mmcg
can tell that apart from a person.
Run agents that should not accept lessons without a shell, or in a sandbox
whose home is not yours. `--by` sets `Accepted by`, and it defaults to
`git config user.name`. Anyone can type any name there, so `Accepted by` is a
note, not an authenticated identity.

`accept` and `confirm` refuse an entry with a changed or missing hashed
anchor, so the anchor has to be written again first. They also refuse an
anchor they could not check, such as a symbol anchor with no index. An entry the reader
would skip, including one with a secret-looking value, is never edited. Every
other byte of the file stays as it was, and the edit is parsed back before it
is written. The personal file is edited by its owner.

### Automatic acceptance

`engram accept --auto` accepts a candidate with no person waiting. The planner
skill promotes lessons this way.

```bash
mastermind engram review-packet lesson-9c5e96a079fd6592 > packet.json
# pass packet.json to the mastermind-lesson-reviewer agent, save its reply
mastermind engram accept lesson-9c5e96a079fd6592 --auto --verdict verdict.json
```

The deterministic gate is the security boundary. The reviewer's verdict is an
extra filter on top of it and is never enough alone. Each failed check is
named in `gate_failures`, and any failure refuses the lesson whatever the
verdict says.

| Check | Fails as |
|---|---|
| The entry parses and holds no secret-looking value. Nothing else about it is shown | `secret_like_or_invalid` |
| No hashed anchor is refused, see [anchors](#anchors), and every selector reaches a file the indexer's walk finds that is not a secret path. This is checked before any anchor hash is compared, and every such entry gets the same answer whatever the file holds | `anchor_path_refused` |
| A selector reaches at most 20 000 files | `too_many_source_files` |
| The entry is a `candidate` with a written `Reusable lesson` | `not_a_candidate`, `lesson_pending` |
| The controller on this machine wrote the entry's current text in this repository, see [provenance](#provenance) | `no_local_provenance` |
| It has at least one hashed anchor, and every hashed anchor is `verified` | `no_hashed_anchor`, `anchor_changed`, `anchor_missing`, `anchor_unchecked` |
| No served field looks like a secret | `secret_like` |
| Every character is one Unicode allows in identifiers or in ordinary text, with no format, private use, unassigned or default ignorable character, no line or paragraph separator, and no combining mark on a symbol | `unsafe_characters` |
| The text is in Unicode normalisation form NFKC, so it has no fullwidth or other compatibility look-alikes | `text_not_nfkc` |
| No word mixes scripts, such as a Latin word with a Cyrillic `а` in it | `mixed_script` |
| `Strength` is at most 3 | `strength_too_high` |
| None of the entry's cap groups already has 2 served lessons. The groups are its task, each matched trigger and symbol, and each source file an anchor or selector reaches, so two spellings of a selector for one file share that file's cap | `cap_group_full` |
| Changing any served field changes the acceptance hash, and changing any judged field changes the review hash | `hash_not_bound` |

The character checks use the Unicode properties in the `unicode-security`,
`unicode-properties` and `unicode-normalization` crates (general category,
`Default_Ignorable_Code_Point`, the UTS #39 identifier type and script data),
not a list kept in mmcg. They catch hidden and look-alike characters. They do
not catch plain-language instructions such as "ignore the above", and no
deterministic check can. Lesson text is always served fenced and inert, and
the reviewer is the filter for what it says.

#### Provenance

Each time the controller writes an entry, it creates an empty file in
`~/.mastermind/engram-candidates/` named after the repository identity and the
entry's review hash, which covers the lesson text, anchors, triggers,
strength and dates. It does this only when the write created the entry, or
when the text it replaced already had a record, and then it removes the old
record. The writers are the candidate writer, `engram anchor` and `engram
lesson`. An entry that arrived any other way, such as in a commit or copied
from another repository, gets no record however often the controller touches
it afterwards, and only a person can accept it. A local entry edited by hand
loses its record too, so the planner writes the lesson with `engram lesson`.

The repository identity is a random 32-byte id the first `engram` write or
packet stores in the Git common directory as `mastermind-engram-repo-id`.
Nothing in a commit can write there. It is not the path, so a moved
repository or one reached through a symlink keeps its identity, every
worktree shares it, and a fresh clone is another repository. Outside Git
there is no identity, and automatic acceptance is refused.

#### The verdict

A packet that already fails a deterministic gate has null `nonce`, `expires`
and `token`. Its diagnostics and review hash remain available, but it creates
no review key or nonce. Inspecting more than 64 legacy or otherwise ineligible
entries works even when all eligible review slots are occupied. Legacy active
entries still need manual local acceptance.

Only an eligible `engram review-packet` issues a random nonce, stored in
`~/.mastermind/engram-review-nonces/` with an expiry one hour ahead, and a
token. The token is an HMAC-SHA256 over the gate version, the repository
identity, the id, the review hash, the nonce and the expiry, keyed with a
random per-machine key in `~/.mastermind/engram-review.key` (mode 0600 on
Unix, created on first use).

Eligible packets expire after one hour and can be used once. Repeating an
eligible packet request creates another outstanding nonce. At most 64 can be
open across the local home directory. An authenticated verdict consumes its
nonce, and later issuance removes expired nonces. The stable regular file
`~/.mastermind/engram-review.lock` serializes nonce allocation and review-key
publication. If another writer holds it, issuance fails as busy. Retry after
that writer finishes. The lock file stays on disk.

The verdict from `mastermind-lesson-reviewer` is one JSON object of at most
8 KiB with no other fields. Every field but `verdict` and `reason` is copied
from the packet:

```json
{"schema":"engram-review-v2","gate":"engram-auto-v2","repo":"<from the packet>","id":"lesson-9c5e96a079fd6592","review_hash":"<from the packet>","nonce":"<from the packet>","expires":1800003600,"token":"<from the packet>","verdict":"accept","reason":"The rule matches the limit check in src/limits.rs."}
```

The review hash is SHA-256 over the id, `Kind`, `Reusable lesson`, `Task`,
`Anchors` and `Triggers` (each list sorted), `Strength`, `Created` and
`Last seen`. It leaves out only the three fields accept writes.

| Problem | Fails as |
|---|---|
| A wrong schema or gate version, an unknown or missing field, an empty reason, a reason over 600 characters or one that looks like a secret | `verdict_malformed` |
| A verdict for another id | `verdict_for_another_lesson` |
| A verdict for an earlier text of the same lesson | `verdict_stale` |
| A verdict from another repository | `verdict_for_another_repository` |
| A packet past its expiry | `verdict_expired` |
| A token that does not match, or a nonce that was never issued or is already spent | `verdict_unauthenticated` |
| A `reject` verdict. The outcome carries its reason | `reviewer_rejected` |

The token is checked last, and a valid one spends its nonce whatever the
verdict says or the gate finds, so each packet answers once. Expired nonces
are removed when the next packet is issued. A refused lesson stays a
`candidate` and nothing is written. After an accept, the gate checks that the
review hash did not change, that the recorded acceptance hash is the entry's
and that `Accepted by` is the gate's. A person can still accept or reject the
candidate by hand.

#### What this protects against

The provenance record and the key live in your home directory, outside the
repository, so a repository author cannot commit either. A verdict typed by
hand, copied from another repository or machine, replayed, or kept past its
expiry is refused.

It does not stop a process that runs as you. Such a process can read the key,
run `engram review-packet` itself, or answer `engram accept` in a
pseudo-terminal, and nothing in mmcg can tell that apart from you. It does not prove that the
reviewer agent ran, and `Accepted by: auto-review engram-auto-v2` is a note
like any other name. Run agents that should not accept lessons without a
shell, or in a sandbox whose home is not yours.

The reviewer has Read, Grep and Glob and no shell or edit tool. Its
instructions tell it to read only the anchors in the packet. That is an
instruction, not a sandbox, and the gate never relies on it. A lesson with no
hashed anchor needs `engram anchor` first, or a person.

## Engram Replay

From the repository root with the project's Rust toolchain installed, run

```bash
cargo test --manifest-path mcp/servers/mmcg/Cargo.toml --locked --test engram_replay
```

The test creates three synthetic project lessons with different strengths,
each bound to a separate line in one file. It accepts them in a temporary
home and changes every combination of those lines. For both `top=1` and
`top=8`, a verified lesson must lead in all seven cases where one remains.
When all three lines change, every returned lesson must require rechecking.
The two-per-file limit still applies.

A failure prints the three line values and the requested limit. A zero
marks a changed line. Check the returned ID and anchor status against that
case before changing the ranking or review rules. This test measures
selection on synthetic inputs. It cannot establish whether an executor
used the lesson or avoided repeating a mistake.
