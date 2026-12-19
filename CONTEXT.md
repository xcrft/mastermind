# Mastermind — Context

## Identity

| Topic | Definition |
|---|---|
| Product | Local codegraph and task-evidence workflow for coding agents |
| Runtime | Rust CLI/MCP server and portable client skills |
| Users | Maintainers and teams planning, implementing, and reviewing repository changes |
| Evidence boundary | Mechanical checks, execution records, and semantic judgments remain distinct |

See [how it works](README.md#how-it-works) for components and trust boundaries.

## Active goals

- Align CLI, MCP, installed instructions, documentation, and evaluation contracts.
- Preserve project knowledge with inspectable sources and explicit review.

## Decision log

### 2026-07-19 — Markdown remains authoritative project memory

- **Decision:** Keep CONTEXT, archived context, task evidence, and reviewed lessons authoritative. SQLite is a rebuildable retrieval index.
- **Why:** Knowledge must survive index rebuilds and remain readable without Mastermind.
- **Status:** active
- **Supersedes:** none
- **Provenance:** Repository maintainer requested the context and lessons lifecycle.
- **Evidence:** [indexer.rs](mcp/servers/mmcg/src/indexer.rs), [context_doctor.rs](mcp/servers/mmcg/src/context_doctor.rs), [lessons.rs](mcp/servers/mmcg/src/lessons.rs), and their tests.
- **Alternatives rejected:** Authoritative SQLite memory and automatic promotion of audit findings into active lessons.
- **Source:** Implementation and verification recorded on 2026-07-19.
- **Reusable lesson:** Separate mechanical observations from reviewed guidance.

### 2026-10-14 — The native reviewer answers through a schema-validated structured output

- **Decision:** `review-task run` passes Claude Code `--json-schema` with the closed `NativeAssessment` schema. The reviewer answers through Claude Code's `StructuredOutput` tool, which re-prompts the same model when the answer does not match. Mastermind still parses `result` strictly and requires it to equal `structured_output`; a rejected `StructuredOutput` attempt is not a tool error. New review receipts use policy v2 (Claude Code 2.1.290 or later); v1 stays frozen for historical admission.
- **Why:** Prompt-only output rules failed in practice. A reviewer fenced its JSON and added a field, and the whole paid review was discarded.
- **Status:** active
- **Supersedes:** none
- **Provenance:** A collaborator's report of a lost native review; the captured stream matched the receipt digests.
- **Evidence:** [invocation.rs](mcp/servers/mmcg/src/invocation.rs), [review_invocation.rs](mcp/servers/mmcg/src/review_invocation.rs), [task-runtime.md](docs/reference/task-runtime.md), and their tests.
- **Alternatives rejected:** Stripping a Markdown fence (contradicts the documented assessment-source rule and leaves extra fields), a repair pass by a second model (can change verdicts while the record names the first reviewer), and prompt-only rules (already present and ignored).
- **Source:** Implementation and verification recorded on 2026-10-14.
- **Reusable lesson:** Enforce a model's output shape where the answer is generated, keep the strict parse as a second check, and version any contract that stored receipts depend on.

### 2026-12-19 — Measured experiments use an opt-in lab profile with Markdown question cards

- **Decision:** Measured research questions run on one Markdown question card per question, kept by two skills in the opt-in `lab` profile (also in `full`) and a standard-library Python helper. The path sits outside the task controller: no task state, no `run-task`, no new CLI command, schema or subagent. The plan is frozen by a digest before the first measurement, a failed attempt keeps the verdict `unmeasured`, and a promoted claim needs an independent re-score with `review: match`.
- **Why:** A task's lifecycle state cannot express an unmeasured outcome, because a technical stop is neither success nor failure of the question. The installed workflow block and the planner skill sit at their byte budgets, so a fourth path cannot join the default install without changing routing in every project.
- **Status:** active
- **Supersedes:** none
- **Provenance:** A contributor's field report from a research campaign run with Mastermind, received on 2026-12-19. It reports no measured saving, and the outcome it asks for has no instrument yet.
- **Evidence:** [lab guide](docs/guides/lab.md), [lab ledger skill](skills/workflow/mastermind-lab-ledger/SKILL.md), [lab rescore skill](skills/workflow/mastermind-lab-rescore/SKILL.md), [helper tests](tests/validation/test_lab_ledger.py), [install.js](npm/mastermind/bin/install.js).
- **Alternatives rejected:** Native `mastermind` commands for cards (a CLI and record contract before maintainers agree on the format; the card format stays valid if the helper later moves to Rust), a fourth row in the installed workflow block (the block is 9,992 of 10,000 bytes and would change routing in every project), a new `mode` in the task controller (branches the closing path and puts cards in front of `status` and `ci`), and a subagent (Codex installs none).
- **Source:** Implementation and verification recorded on 2026-12-19.
- **Reusable lesson:** Keep a new workflow out of the default install until its routing is measured.

## Domain glossary

| Term | Meaning |
|---|---|
| Lesson candidate | Audit signal awaiting review before use as guidance |
| History review | Decision about further CONTEXT or lesson updates, bound to the reviewed file revisions |
