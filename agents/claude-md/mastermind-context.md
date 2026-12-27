---
name: mastermind-context
description: Template for CONTEXT.md. Record project goals, decisions and constraints that readers cannot infer from the code.
metadata:
  version: 0.2.0
  authors:
    - mastermind
  tags:
    - claude-md
    - context
    - workflow
---

<!--
Copy the marked section to CONTEXT.md in the project root. Keep commands and
style rules in the client instructions and task progress in .mastermind/tasks/.
When a section exceeds about 50 entries, move the oldest half to
CONTEXT-archive-<YYYY>.md and link to it.
-->

<!-- ─── COPY FROM HERE ─── -->

# <PROJECT_NAME> — Context

## Identity

**Purpose:** <What the project does and where its scope ends>

**Primary users:** <Who uses it and for what>

## Active goals

- <A current goal and how you will know it is complete>

## Decision log

<!--
Add a dated level-three heading for each decision, newest first. Include
Decision, Why, Status, Supersedes, Provenance, Evidence, Alternatives rejected,
Source, Reusable lesson and, if available, Critic verdict. Keep the original
entry when another decision supersedes it.
-->

## Known gotchas

<!-- Record what triggers the problem and how to avoid it. Keep prior entries. -->

## Domain glossary

<!-- Define terms that have a specific meaning in this project. -->

## External dependencies

<!-- Record service limits and vendor requirements that affect the design. -->

## Don't-touch list

<!-- Name the affected files and explain what depends on them. -->

## How this file gets updated

During task review, the planner removes completed goals and adds any decisions
or constraints that future maintainers need. Link technical claims to evidence.
Approval records who agreed to a decision.

For structured tasks, submit the Context and Lesson decisions with
`mastermind review-task submit`. Both must be `no_change` to finish.

Only legacy tasks need edits to `history-review.md`. Keep the audit snapshot,
mark Context and Lesson as `updated` or `not applicable` and explain why.

<!-- ─── COPY TO HERE ─── -->
