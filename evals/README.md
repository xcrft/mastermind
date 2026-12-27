# Evaluation

Start with `just eval-harness` to check the Python tests, corpus and skill
catalogue without a model. Run `just bootstrap` first if you don’t have
the project’s Python environment. Run all commands from the repository root.

To measure an agent’s answers, choose a suite below. Model runs use your
account and can incur charges. The [scorecard](scorecard.md) links to the
results and explains what each run measured.

| Package | What it checks | Runbook |
|---|---|---|
| `behavior` | Shipped roles and workflow skills on planted cases | [Behavioral evaluations](behavior/README.md) |
| `benchmark` | Matched research trials, blinded review and paired cost analysis | [Research benchmark](benchmark/README.md), [offline review](benchmark/REVIEW.md) |
| `control` | Completion guards, a finite model and selected CLI regressions | [Completion control checks](control/README.md) |
| `fixtures` | Frozen concept-retrieval queries and source anchors | [Concept relevance fixtures](fixtures/README.md) |
| `intake` | The prompt-refiner protocol on 40 cases | [Refiner evaluation](intake/README.md) |
| `persona` | Mining replay and profile delivery | [Persona evaluations](persona/README.md) |
| `selection` | Skill descriptions, routing cases and catalogue | [Skill selection](selection/README.md) |
| `shared` | Bounded subprocess supervision for the other packages | [Test instructions](../tests/README.md) |

Tests live in `tests/evals/<package>/`, shared disposable fixtures in `tests/evals/support/`, and repository checks in `tests/validation/`.

## Run the checks

| Goal | Command |
|---|---|
| Python tests and the research corpus check, with the `.venv` from `just bootstrap` | `just eval-harness` |
| Python tests with the system Python | `python3 -m unittest discover -s tests -t .` |
| One package | `python3 -m unittest discover -s tests/evals/benchmark -t .` |
| Research corpus source bindings | `python3 -m evals.benchmark.corpus --source-repo . --require-current` |
| Completion model only | `python3 -m evals.control --model-only --output /tmp/new-control-report` |
| Full control and CLI integration | `python3 -m evals.control --output /tmp/new-control-report` |
| Local extraction labels | `mastermind miner hooks evaluate-local --input evals/persona/local.json` |
| Index latency and memory | `just benchmark-index` |
| All behavioral suites with a model | `just evals --model sonnet` |

In an agent session, run them outside the Bash sandbox, because the control and process tests bind local ports and manage process groups. Full control integration also needs Rust, Git and Node.

## Keep retained results intact

Leave the files in `evals/baselines/` unchanged. To correct a result,
rerun the experiment and save a new report. A
`mastermind-public-report-projection` records the original SHA-256 and
the fields redacted for publication. Use the private original for review
and runtime checks.

For a comparison, keep the cases, source digests, model, CLI and budgets
the same. Count every planned attempt, including failures. Check acceptance
before claiming a saving. See [Compare paired outcomes](benchmark/REVIEW.md#compare-paired-outcomes).
