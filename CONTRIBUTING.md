# Contributing

To change Mastermind, run the commands below from the repository root.
For help installing it in another project, see [Getting started](docs/getting-started.md).

## Set up

Install `rustup`, Node.js 24 or later, Python 3.11 or later,
[just](https://github.com/casey/just) and `cargo-deny`. Rustup reads the
[pinned toolchain](rust-toolchain.toml) and installs Clippy and rustfmt.
The Windows npm update test also uses PowerShell 7 (`pwsh.exe` on `PATH`).

```bash
just bootstrap
just check
```

`bootstrap` sets up the Python environment in `.venv`. Run `just check`
before pushing. It checks formatting, runs Clippy and the tests, validates
project files and checks dependencies. Run it outside the command sandbox.
Lens needs a local port and the CLI tests manage process groups.

## Run a focused check

| Change | Command |
|---|---|
| Rust | `just test`, `just lint` and `just fmt-check` |
| Documentation or repository contracts | `just validate`, see [scripts](scripts/README.md) |
| Python tests | `just eval-harness`, see [tests](tests/README.md) |
| npm installer | `just npm-test` |
| Native npm packaging, from local tarballs in a temporary project | `just npm-smoke-native` |
| Lens frontend | `just lens-ui-test` |
| Control-loop characterization | `just eval-control .mastermind/research/control-loop` |
| Index performance | `just benchmark-index`, see [benchmark method](docs/benchmarks.md) |
| Rust tests on Linux, from committed `HEAD` in Docker | `just test-linux` |
| Model-backed evaluations, with an authenticated Claude CLI | `just evals`, see [evals](evals/README.md) |
| Release commit | `just release-check`, see [cutting a release](scripts/README.md#cutting-a-release) |

Local Clippy covers only your host target. CI in `.github/workflows/ci-mmcg.yml`
runs the full suite and an end-to-end smoke against `tests/ci-fixture/` on
Linux (x86_64 and aarch64 with gnu and musl), macOS (aarch64) and Windows
(x86_64 and aarch64 with MSVC).
macOS Intel is not tested per pull request. Code under `#[cfg(unix)]` or
`#[cfg(windows)]` needs a look at the imports it shares with other platforms.

The dev profile in `mcp/servers/mmcg/Cargo.toml` keeps `debug = 1`, because
guarded execution refuses a Mastermind executable over 256 MiB and full debug
information can push a debug build past that.

## Find the code

| Path | Responsibility |
|---|---|
| `mcp/servers/mmcg/` | Rust CLI, indexer, SQLite store, MCP and Lens backend |
| `mcp/servers/mmcg/assets/lens/` | Lens frontend |
| `skills/`, `agents/` | Installable skill and agent instructions |
| `schemas/` | Versioned JSON contracts |
| `npm/` | npm wrapper and platform packages |
| `action.yml`, `Dockerfile.audit-action` | GitHub Action runtime |
| `docs/` | Guides and reference, indexed in the [README](README.md#what-you-can-do) |
| `scripts/`, `tests/`, `evals/` | Validation, packaging, tests and evaluation tools |

## Write the docs

Write for someone trying to finish a task. Give them a command they can
try, tell them what to expect and show how to recover if it fails.
Check flags against `--help`. Link to the reference for details.

Keep release notes in the [changelog](CHANGELOG.md) and measurements with
their sources and limits in `evals/baselines/`. Treat fixture Markdown as
test input. If you change a project template, run `just sync-templates`
and `just validate`.

## Open a pull request

Describe the changed behavior, compatibility impact, tests and the checks you
did not run, with screenshots when rendered behavior changes. Discuss breaking
CLI, schema or workflow changes before you implement them. Write the commit
subject as an imperative sentence that names the outcome, for example
`Refuse spec lines the gate parsers cannot read`.

Releases go through the repository release workflows in
[cutting a release](scripts/README.md#cutting-a-release). Report
vulnerabilities through [SECURITY.md](SECURITY.md) and other issues with the
[bug template](.github/ISSUE_TEMPLATE/bug.md). Participation follows the
[Code of Conduct](CODE_OF_CONDUCT.md).
