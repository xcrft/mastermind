<p align="center">
  <img src="docs/assets/brand/mastermind-mark.svg" alt="Mastermind logo" width="96">
</p>

<h1 align="center">Mastermind</h1>

<p align="center">Find callers, trace imports and review changes in your repository.</p>

<p align="center">
  <a href="https://www.npmjs.com/package/@xcraftmind/mastermind"><img src="https://img.shields.io/badge/npm-v5.3.2-CB3837?logo=npm" alt="npm version 5.3.2"></a>
  <a href="https://github.com/xcrft/mastermind/actions/workflows/ci-mmcg.yml"><img src="https://github.com/xcrft/mastermind/actions/workflows/ci-mmcg.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-4f46e5.svg" alt="MIT license"></a>
</p>

Suppose you’re about to rename `charge`. Which files call it? Which tests
might break? Mastermind builds a local index so you and your coding agent can
look up those answers without sending the repository to a model.

## Quick start

With Node.js 24 or later, install the CLI and run these commands from the
root of a Git repository. Replace `charge` with a function in your code.

```bash
npm install -g @xcraftmind/mastermind
mastermind index .
mastermind query callers charge
```

Look for the calling function, file and line in the result. Run
`mastermind index .` after edits or leave `mastermind watch` running in
another terminal.

`mastermind init` sets up Git exclusions. If you only run `index`, add
`/.mastermind/mmcg.db*` to `.git/info/exclude` in a standard checkout
to keep the database and its lock files out of commits.

### Review a change

Use the branch you started from in place of `main`. The first command lists
affected code and possible tests. The second prints a local URL for Lens,
where you can follow a change from the diff to its callers.

```bash
mastermind impact --since main
mastermind ui --since main
```

<p align="center">
  <img src="docs/images/lens/mastermind-lens-live-desktop.png" alt="Mastermind Lens showing change impact and supporting evidence" width="1000">
</p>

### Connect Claude Code or Codex

On macOS and Linux, setup lets the selected clients read your profile and
suggest preferences from your sessions. You review suggestions before they
take effect. To skip both, add `--mining off --profile-access off` to each
`init` command below. On Windows, use `--mining off`.

Preview the client selection, mining and profile settings. If they look
right, run `init` without `--dry-run --json` and restart your client.

```bash
mastermind init --dry-run --json
mastermind init
mastermind doctor
```

## What you can do

- [Choose clients, update or uninstall](docs/getting-started.md). For Cursor,
  Continue and other clients, [connect over MCP](docs/integrations/generic-mcp.md).
- [Review a diff in Lens](docs/reference/lens.md), [import reports](docs/fact-ingestion-sdk.md)
  or [check architecture rules](docs/reference/policy.md).
- [Write a task spec and check the result](docs/workflow.md). The
  [GitHub Action](docs/github-action.md) can publish verified audit results.
- [Review personal preferences](docs/guides/persona-hooks.md), [choose agent effort](docs/guides/effort-routing.md)
  or [run an experiment](docs/guides/lab.md).
- [Search by concept](docs/reference/concept-search.md) or
  [query several repositories](docs/team-graph.md).

## How it works

The CLI, Lens and the MCP server share one local index. Indexing and queries
run without a model. Your client chooses the model and controls tool access.
[These options](docs/reference/persona.md#hook-processor-contract) make
separate model requests.

For delegated work, write down the files an agent may change and the checks
it must run. Mastermind compares the result with that plan. A passing check
shows what ran against those files. You still need to review the change.

## Limits

- The [code index](docs/reference/mmcg.md#language-coverage) follows syntax.
  Generated code, cross-language calls and ambiguous names can leave gaps.
- Task records are local files you can edit. Checks cannot reproduce a
  network response or a change to an external dependency.
- Native execution uses client permissions and runs on your machine without
  an OS sandbox. Review [permissions](docs/reference/mmcg.md#permission-rules)
  and [hooks](docs/reference/mmcg.md#client-hooks) before you run it.
  [Process supervision](docs/reference/task-runtime.md#process-supervision)
  requires macOS or Linux.

## Reference

[CLI and index](docs/reference/mmcg.md) · [MCP tools](docs/reference/mcp.md) ·
[Specs and reports](docs/reference/spec-and-report.md) · [Task runtime](docs/reference/task-runtime.md) ·
[Profiles](docs/reference/persona.md) · [Profile evidence](docs/reference/persona-evidence.md) ·
[Examples](docs/examples/) · [Evaluation results](evals/scorecard.md)

## Build from source

To install just the native CLI, use Rust 1.96 or later. Run `mmcg` in place
of `mastermind`. The npm package includes the client workflows.

```bash
cargo install --path mcp/servers/mmcg --locked
```

See [Contributing](CONTRIBUTING.md) to set up tests. [Report a bug](https://github.com/xcrft/mastermind/issues),
[report a security issue privately](SECURITY.md) or [read the changelog](CHANGELOG.md).

## License

[MIT](LICENSE).
