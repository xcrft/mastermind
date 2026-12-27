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

Start in the root of a Git repository with Node.js 24 or later.

1. Install the CLI and build the local index.

   ```bash
   npm install -g @xcraftmind/mastermind
   mastermind index .
   ```

   Check the last line for `failed 0`. If a file failed, fix the error
   listed beside its path and run the index command again.

2. Look up a function in your project. Replace `charge` with its name.

   ```bash
   mastermind query callers charge
   ```

   Each result gives you the calling function and its location. If several
   functions share the name `charge`, check which one each caller uses.

Run `mastermind index .` after edits or leave `mastermind watch` running
in another terminal.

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

1. Preview the changes from the repository root.

   ```bash
   mastermind init --dry-run --json
   ```

   Check the clients, mining mode and profile access in `settings`.

2. If the settings look right, apply them and check the installation.

   ```bash
   mastermind init
   mastermind doctor
   ```

   Restart your client and look for `mmcg` in its MCP panel.

## What you can do

| Task | Where to start |
|---|---|
| Find the ten symbols with the most callers | `mastermind query centrality --top 10` |
| Find files that import each other | `mastermind query dependency-cycles` |
| Look for code when you don't know the function name | [Search by concept](docs/reference/concept-search.md) |
| Trace a change across projects | [Query several repositories](docs/team-graph.md) |
| Inspect a diff and its callers | [Review a change in Lens](docs/reference/lens.md) |
| Add results from other tools | [Import reports](docs/fact-ingestion-sdk.md) |
| Catch imports that cross a project boundary | [Set architecture rules](docs/reference/policy.md) |
| Delegate a change and check the result | [Write a task spec](docs/workflow.md) |
| Publish verified results on a pull request | [Set up the GitHub Action](docs/github-action.md) |

See [client setup](docs/getting-started.md) to switch clients, update or
uninstall. For Cursor, Continue and other clients, [connect over MCP](docs/integrations/generic-mcp.md).

## How it works

The CLI, Lens and the MCP server share one local index. Indexing and queries
run without a model. Your client chooses the model and controls tool access.
Check [which options call a model](docs/getting-started.md#which-options-call-a-model)
before you enable them.

For delegated work, write down the files an agent may change and the checks
it must run. Mastermind compares the result with that plan. A passing check
shows what ran against those files. You still need to review the change.

## Limits

- The [code index](docs/reference/mmcg.md#language-coverage) follows syntax.
  Generated code, cross-language calls and ambiguous names can leave gaps.
- Task records are local files you can edit. Checks cannot reproduce a
  network response or a change to an external dependency.
- Native execution uses your client's permissions and runs on your machine
  without an OS sandbox. Review the [permissions](docs/reference/mmcg.md#permission-rules).
  Check which [hooks](docs/reference/mmcg.md#client-hooks) can run.
  [Process supervision](docs/reference/task-runtime.md#process-supervision)
  requires macOS or Linux.

## Reference

| Topic | Guides |
|---|---|
| Code search | [CLI and index](docs/reference/mmcg.md) · [MCP tools](docs/reference/mcp.md) |
| Tasks | [Specs and reports](docs/reference/spec-and-report.md) · [Task runtime](docs/reference/task-runtime.md) · [Examples](docs/examples/) |
| Agents | [Personal preferences](docs/guides/persona-hooks.md) · [Agent effort](docs/guides/effort-routing.md) |
| Profiles | [Settings](docs/reference/persona.md) · [Profile evidence](docs/reference/persona-evidence.md) |
| Evaluation | [Run an experiment](docs/guides/lab.md) · [Results](evals/scorecard.md) |

## Build from source

To install just the native CLI, use Rust 1.96 or later. Run `mmcg` in place
of `mastermind`. The npm package includes the client workflows.

```bash
cargo install --path mcp/servers/mmcg --locked
```

See [Contributing](CONTRIBUTING.md) to set up tests.

[Report a bug](https://github.com/xcrft/mastermind/issues) · [Report a security issue privately](SECURITY.md) · [Changelog](CHANGELOG.md)

## License

[MIT](LICENSE).
