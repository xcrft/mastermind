# Task contract templates

Direct mode has no task file. Start normal work with codegraph evidence and
repository tests.

## Verified

Use `mastermind new-spec "<description>" --mode verified` in the repository
root. Keep the generated task ID. The example below assumes a Python project
with `src` and `tests` packages, an existing `total` function and a new test
module. Replace the paths, snapshot and commands with the project's own.

````markdown
---
id: "001"
title: Return zero for an empty price list
mode: verified
risk: low
touches:
  - file: src/pricing.py
    symbols: [total]
creates: [tests/test_pricing.py]
expected_docs: []
verify:
  - cmd: python3 -m unittest tests.test_pricing
    run:
      id: pricing
      argv: [python3, -m, unittest, tests.test_pricing]
      cwd: .
      timeout_secs: 60
  - cmd: python3 -m unittest discover -s tests -t .
    run:
      id: gate
      argv: [python3, -m, unittest, discover, -s, tests, -t, .]
      cwd: .
      timeout_secs: 300
acceptance:
  - id: empty
    statement: An empty price list returns zero.
    checks: [pricing, gate]
  - id: populated
    statement: A nonempty price list still returns the sum of its entries.
    checks: [pricing, gate]
---

# Return zero for an empty price list

## Goals
Give callers a numeric total for every price list.

## Scope
Change `total` in `src/pricing.py` and add `tests/test_pricing.py`.
Keep the function signature and input validation unchanged.

## Acceptance Criteria
- [ ] `total([])` returns `0`.
- [ ] `total([3, 5])` still returns `8`.

## Pre-edit Snapshot
- `total` — 0 callers; signature `def total(prices)`

## Implementation Plan
Cover both inputs, then remove the special case that returns `None`.

## Tests Plan
Assert the result for an empty list and a list with two different prices.

## Final Verification
```bash
python3 -m unittest tests.test_pricing
python3 -m unittest discover -s tests -t .
```
````

Before approval, run `mastermind verify-spec <spec> --require-index` on the
current index. Compare the declared files with the request and trace each
criterion to its check IDs and assertions. A valid spec can still allow an
unrelated edit or omit a requirement. Keep search misses and other research
notes outside `Pre-edit Snapshot`. Omit that section when no existing symbol
changes.

Use literal `FIND:` / `CHANGE TO:` blocks only when exact replacement is part
of the contract. Otherwise acceptance criteria define correctness.
`FIND:` stands alone above its fence and needs a repository-relative File
marker and readable pre-edit contents. After the replacement, check with
postflight, because `verify-spec` still tests the old precondition. Review
CHANGE TO against the diff and the final verification evidence.

Retain the generated scope frontmatter. Use `touches` for existing files and
`creates: [src/new.py, docs/new.md]` for additions. A new required document also
belongs in `expected_docs`. Existing drafts allow another preflight, but an old
baseline file cannot be relabeled as a creation. Mirror every required Final Verification
command in `verify[].cmd`, including its arguments. Legacy `VERIFY:`,
`**VERIFY**:` and `**VERIFY:**` command lines are also machine-checked; labels
and ordinary shell fences are not.

Strict mode requires symbols for each existing file by default. For a deliberate
file-level change, such as Markdown, YAML, a notebook, or adding tests to an
existing file, declare the scope and why a symbol snapshot does not apply:

```yaml
touches:
  - file: tests/test_api.py
    scope: file
    reason: Add new tests without changing existing test functions
```

Omit `symbols` for file scope. File admission, postflight, verification, index
requirements and removal checks remain in force.

For file removals use `scope: delete` with a nonblank `reason` and no `symbols`.
For moves, declare the source as a deletion and the destination in `creates`.
Removed APIs still require `breaking_changes.removed_symbols`. A move without
content changes and declarations inside function bodies need none. Repeating
`run-task --pre-only` can admit a proven deletion against retained initial
inputs. Standalone `verify-spec` still checks current files.

The planner must replace the generated `acceptance` placeholders and map every
criterion to relevant `verify[].run.id` checks before preflight. Each command
label must match its displayed argv. All checks listed for a criterion are
required. Run them through `mastermind verification run <spec> --id <id>` after
implementation, then inspect `mastermind acceptance status <spec> --json`.
Markdown checkboxes and executor pass claims do not satisfy these requirements.
Review whether the chosen tests actually cover the criterion: a current passing
run establishes the declared evidence requirement, not semantic entailment.

## Strict additions

Start with `--mode strict` and retain the generated sections that are material:

- alternatives and decision rationale;
- risk/evidence ledger;
- rollback or migration boundary;
- design critic verdict;
- security review for auth, secrets, permissions, tool/agent boundaries, or
  supply-chain changes.

Do not pad strict sections with generic advice. Every claim must point to
codegraph, repository, test, or operational evidence.

## Ownership and lifecycle

- Planner owns `spec.md` and scope approval.
- Executor owns `<task>/executor-report.md` and never writes lifecycle state.
- `mastermind run-task` owns `<task>/state.json`, `audit.md`, lessons, and
  release-note eligibility.
- Post-flight requires the canonical report and compares it with the spec,
  index, and real diff.
