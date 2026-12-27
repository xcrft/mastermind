# Run a measured experiment with question cards

Does a smaller prompt save tokens on the same tasks? Put the question, test
cases and scoring rule on one Markdown card. Freeze the plan before the
first run. If a run produces no measurement, mark the attempt `failed` and
leave the card verdict `unmeasured`. Get an independent score before
promoting a claim.

Run the Python helper yourself. It makes no model calls and keeps the card
separate from task state. Use your client to start the independent review.

## Choose the path

| The work is | Use |
|---|---|
| A question that a measurement on data or a model run settles: an experiment, an ablation, a benchmark comparison | A question card, with the `lab` skills |
| A change to code that several questions share: the metric, the split, ingestion, evaluation, training infrastructure, submission or export | A Verified or Strict task, see [the workflow](../workflow.md) |
| A repository fact | [`mastermind-codegraph-research`](../../skills/workflow/mastermind-codegraph-research/SKILL.md) |
| A failure with no known cause | [`mastermind-investigation-ledger`](../../skills/debugging/mastermind-investigation-ledger/SKILL.md) |

A card never relaxes a live task contract. When a fix to shared code is needed
while a card is open, the fix is a task and the card waits.

## Install the profile

The `lab` profile installs the core skills plus
[`mastermind-lab-ledger`](../../skills/workflow/mastermind-lab-ledger/SKILL.md)
and [`mastermind-lab-rescore`](../../skills/workflow/mastermind-lab-rescore/SKILL.md).
The `full` profile installs them too. `core`, `frontend` and `security` never do.

```bash
mastermind update --workflow-only --client claude --profile lab
```

Use the npm package. For Codex, substitute `--client codex`. Restart the client
after switching profiles. A profile replaces the previous selection for that
client across repositories. Choose `full` to keep all optional skills or
`core` to return to the default. Cards stay in your repository.

`install`, `update`, `list` and `doctor --workflow` accept `--profile lab`.
The skill asks the owner once before it creates the first card in a repository
with no card directory and no instruction-file entry for this path.

## Cards

A card is `Q<NNN>-<slug>.md` in the card directory, `lab/` by default. Create it
with the helper, then fill it in.

| Section | Holds |
|---|---|
| Header | `id`, `question`, `verdict`, `claim`, `review` and `frozen_plan_sha256`, one `key: value` line each between two `---` lines |
| `## Plan` | Prediction, Control, Treatment, Cohort and split, Fit exposure, Metric and operating point, Useful effect, Stop rules. All eight need a value before the freeze |
| `## Run` | The command, the output directory, the environment and the budget. Free text outside the freeze |
| `## Attempts` | One table row per attempt: `#`, `UTC`, `Outcome`, `Evidence or error`, `Fix and resume point` |
| `## Decision` | Result and Decision, one `- Key: value` line each |
| `## Independent check` | Reviewer, Recomputed and Discrepancies, filled by the re-score |

Plan, Attempts, Decision and Independent check must each appear once. Run and
other headings are optional free text. Give each named field a single
`- Key: value` line in its section, as in the
[card template](../../skills/workflow/mastermind-lab-ledger/references/question-card.md).

| Header key | Allowed values |
|---|---|
| `verdict` | `unmeasured`, `supported`, `refuted`, `inconclusive` |
| `claim` | `routine`, `promoted` |
| `review` | `none`, `match`, `mismatch`, `could_not_verify` |
| `frozen_plan_sha256` | Empty, or 64 lowercase hex characters |

| Attempt column | Rule |
|---|---|
| Table lines | A line whose first cell is `#` is the header. Every other table line that is not a separator is an attempt row, so a table without its header loses no row. A line with the wrong number of cells is an invalid row and does not shift the numbering of the others |
| Pipes | The opening and closing pipes are optional, so every line of the section with an unescaped pipe is a table line. Write a pipe inside a cell as `\|` and keep notes in a cell |
| `#` | Counts 1, 2, 3 without gaps |
| `UTC` | `YYYY-MM-DDTHH:MMZ`, seconds optional |
| `Outcome` | `running` only on the last row, `measured`, or `failed` |
| `Evidence or error` | Not empty on a `measured` or `failed` row. A `measured` row names at least one path in backticks |

Start a `running` row with its own output directory and recovery command.
Update that row to `measured` when the measurement completes or a frozen
early stop rule yields a result. Cite the rule and evidence. A crash or
budget limit without a measurement is `failed`. Record the error, fix and
resume point, then resume the same question. Changing any Plan field
requires a new card. Record previous exposure to the evaluation data.

The stage of a card is derived and never stored. The first row that applies wins:

| Stage | When |
|---|---|
| `invalid` | The file, the header or a required section cannot be parsed |
| `decided` | A filled Decision and a verdict other than `unmeasured` |
| `abandoned` | A filled Decision and the verdict `unmeasured` |
| `draft` | No digest stored yet |
| `measured` | A digest and a `measured` row |
| `frozen` | A digest and no `measured` row |

## Helper commands

Run the helper at `skills/mastermind-lab-ledger/scripts/lab_ledger.py` under the
client root, for example `~/.claude/skills/mastermind-lab-ledger/scripts/lab_ledger.py`.
Use `python3`, or `python` or `py -3` on Windows. The helper needs Python 3.9 or
later and no package.

| Command | Does |
|---|---|
| `new "<question>"` | Creates the directory when missing, takes the next number after the highest card, and prints the path of the new card. It never overwrites a file |
| `freeze <card>` | Stores the SHA-256 of the Plan in `frozen_plan_sha256`, changes no other byte and keeps the file mode and line endings. Refuses a Plan with an unfilled key, a card that already has an attempt and no digest, and a frozen card whose Plan changed. Freezing an unchanged frozen card writes nothing. A failed write leaves the card as it was |
| `check [card ...]` | Prints `<path>: <code>: <message>` for each finding of the named cards, or of every card in the directory. Only a directory scan compares cards. Exits 1 on any finding |
| `status` | Prints one summary line with the count per stage, one line per open card, then the findings. Exits 0 |

| Option | Applies to | Meaning |
|---|---|---|
| `--dir` | all | Base directory for relative card paths. Without it, pass the path printed by `new`. Creation and directory scans default to `lab` |
| `--evidence` | `check` | Requires each backticked path on a `measured` row to exist and resolve inside `--root`, including through symbolic links |
| `--root` | `check` | The directory evidence paths are relative to. Default the current directory |
| `--json` | `check`, `status` | Structured output with `schema_version` 1 |

| Exit code | Meaning |
|---|---|
| 0 | `new` created a card, `check` found nothing, `freeze` stored or confirmed the digest, or `status` ran, with or without findings |
| 1 | `check` found a problem or `freeze` refused, including an unreadable card |
| 2 | Bad usage, a missing card or directory, or a failed command such as a write error |

The Plan digest is the SHA-256 of the lines after `## Plan` up to the next `## `
heading, with CRLF read as LF, trailing whitespace removed from every line,
outer blank lines dropped and the lines joined by LF. Edits to Run, line endings
and trailing whitespace leave it unchanged.

`status` lists a card when it is a `draft`, `frozen` or `measured`, or has a
finding. Decided and abandoned cards without findings are only counted, so the
view grows with the open cards. A card that cannot be parsed is counted as
`invalid` and listed. Each open card shows id, stage, verdict, claim, review and
the last attempt cut to 80 characters.

## Findings

| Code | Meaning | Fix |
|---|---|---|
| `card_unreadable` | The card is a symbolic link, cannot be read, is not UTF-8 or exceeds 1 MiB before or after adding the digest | Use a regular UTF-8 file and keep large logs in separate artifacts |
| `header_invalid` | The header is malformed, has an unknown or repeated key, a missing key, or an invalid value, or `id` differs from the file name prefix | Correct the header |
| `section_invalid` | A required section is missing or repeated, or a named field occurs twice in its section | Restore the section and remove ambiguous entries |
| `id_duplicate` | A directory scan, `check` without a named card or `status`, found two cards with the same number. Each of them reports it and names the other file | Rename one card to the next free number and its `id` |
| `plan_incomplete` | A Plan key has no value. `freeze` refuses it, and `check` reports it on a card that carries a digest | Fill every Plan key. A frozen card with an unfilled key needs a new card |
| `plan_not_frozen` | An attempt exists but the plan has no digest | Open a new card, freeze it, then run |
| `plan_changed_after_freeze` | The Plan no longer matches the stored digest | Restore the Plan, or open a new card |
| `attempt_invalid` | A row breaks the attempt rules in the table above | Correct the row. Never renumber an earlier row |
| `attempt_still_running` | The last row is `running` and the card has a verdict or a Decision | End the attempt first |
| `verdict_without_measurement` | A verdict other than `unmeasured` without a `measured` row that names an evidence path | Set the verdict back to `unmeasured` or record the measurement |
| `result_missing` | A verdict other than `unmeasured` without a filled Result | Fill Result |
| `claim_without_verdict` | `claim: promoted` or a review other than `none` on an `unmeasured` card | Reset the claim and the review |
| `review_pending` | `claim: promoted` with `review: none` | Hand the card to a fresh agent for the re-score |
| `review_not_passed` | `review` is `mismatch` or `could_not_verify` | Resolve the discrepancy or supply the missing artifact, then review again |
| `review_record_missing` | A review other than `none` without Reviewer and Recomputed filled | Fill the Independent check |
| `evidence_missing` | With `--evidence`, a `measured` row names a path that does not exist under `--root` | Restore the artifact or correct the path |

## Review a promoted claim

1. The session that produced the result sets `claim: promoted` and stops. It
   never fills Independent check.
2. A fresh agent starts with [`mastermind-lab-rescore`](../../skills/workflow/mastermind-lab-rescore/SKILL.md)
   and runs `check --evidence` on the card. Exit 1 with `review_pending` is
   expected at this point. Investigate every other finding.
3. It reads Plan and Attempts, recomputes the cohort and ID coverage, the
   fit-exposure boundary, the metric, the paired difference with its
   uncertainty and the direction from the saved predictions, and only then reads
   Result and Decision. It never retrains, refits or reruns the measurement and
   never edits the card outside the review record.
4. It fills Reviewer, Recomputed and Discrepancies, sets `review`, and runs
   `check --evidence` again. Keep and report `review_not_passed` if the
   result does not pass.

| Review | When |
|---|---|
| `match` | Coverage is complete, fit exposure respects the Plan and each figure agrees within the planned tolerance, exactly by default |
| `mismatch` | A figure, ID set or fit boundary disagrees. The record lists example IDs |
| `could_not_verify` | A missing input or another obstacle prevents the check. The record names the conclusion that cannot be checked |

Promote only with `review: match` and a clean `check --evidence`. The digest
covers only the Plan. If predictions or results change, preserve the old
record in the history, reset `review` to `none` and request a fresh review.

## Limits

| Limit | Consequence |
|---|---|
| Records are local and unsigned | A check finds a broken rule. It does not prove that a result is true or that nobody edited a card |
| The digest covers the Plan only | Run, Attempts, Result and Decision can change without a finding |
| Attempts rely on numbering and Git history | With the owner's authorization, commit the card after each attempt. Only the history can show a deleted last row |
| The check reads each card on its own | It compares cards only for duplicate numbers. It does not count how many questions were tried |
| No task state | `mastermind status` and `run-task` do not see cards |
| No commit, push, publication, spending or external submission | Each needs the owner's authorization |
