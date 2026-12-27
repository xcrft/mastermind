# @xcraftmind/mastermind

[![npm version 5.3.2](https://img.shields.io/badge/npm-v5.3.2-CB3837?logo=npm)](https://www.npmjs.com/package/@xcraftmind/mastermind)
[![CI status](https://github.com/xcrft/mastermind/actions/workflows/ci-mmcg.yml/badge.svg)](https://github.com/xcrft/mastermind/actions/workflows/ci-mmcg.yml)
[![MIT license](https://img.shields.io/badge/license-MIT-4f46e5.svg)](https://github.com/xcrft/mastermind/blob/main/LICENSE)

Use `mastermind` to find callers, inspect a diff or connect Claude Code and
Codex to a local index. This package includes the native `mmcg` executable
and the workflow skills. You need Node.js 24 or later.

## Quick start

From the repository you want to explore, run

```bash
npm install -g @xcraftmind/mastermind
mastermind index .
mastermind query search PaymentService
```

Replace `PaymentService` with the exact name of a class or function.
The index covers code, including Vue SFC script blocks, and Markdown.
To review your changes, run `mastermind ui --since main` and open the
local URL it prints. Replace `main` with your base branch.

## Connect a coding agent

On macOS and Linux, setup enables profile access and lets the active agent
suggest preferences from your sessions. To skip both, add
`--mining off --profile-access off` to both `init` commands. On Windows,
use `--mining off`.

```bash
mastermind init --dry-run --json
mastermind init
mastermind status
```

The first command previews the clients and settings. The second saves your
choices in `.mastermind/setup.json` and applies them. Restart your client,
then run `mastermind doctor` if the server doesn't connect.

## Supported platforms

npm selects a binary for the architecture of Node.js. On Windows ARM64,
install ARM64 Node.js to run natively.

| System | Architectures |
|---|---|
| macOS | arm64, x64 |
| Linux with glibc or musl | arm64, x64 |
| Windows | arm64, x64. Local indexing and client setup only |

## Native runtime storage and updates

```bash
mastermind update --dry-run
mastermind update
```

The preview stays offline. The update replaces the package in its original
npm location and refreshes the workflows. Restart your client to use the
new version. Active MCP sessions can finish on the previous version because
the launchers run a private copy under `~/.mastermind/runtimes/v1/`.

If a session fails to start during an update, wait for the update to finish
and retry. For a locked Windows binary, custom registration or damaged
runtime, see [update and recovery](https://github.com/xcrft/mastermind/blob/main/docs/getting-started.md#native-processes-during-an-update).

## Documentation

Run `mastermind --help` for setup commands and `mmcg --help` for the full CLI.

| Guide | Covers |
|---|---|
| [Getting started](https://github.com/xcrft/mastermind/blob/main/docs/getting-started.md) | Setup, clients, mining modes, updates and removal |
| [Workflow](https://github.com/xcrft/mastermind/blob/main/docs/workflow.md) | Scope, checks, review and completion |
| [Persona hooks](https://github.com/xcrft/mastermind/blob/main/docs/guides/persona-hooks.md) | Capture, candidate review and the optional separate miner |
| [Other MCP clients](https://github.com/xcrft/mastermind/blob/main/docs/integrations/generic-mcp.md) | Cursor, Continue and any stdio MCP client |
| [CLI and index](https://github.com/xcrft/mastermind/blob/main/docs/reference/mmcg.md) | Native commands and language coverage |
| [MCP tools](https://github.com/xcrft/mastermind/blob/main/docs/reference/mcp.md) | The MCP server and its tools |

[Cargo package](https://crates.io/crates/mmcg) · [MIT license](https://github.com/xcrft/mastermind/blob/main/LICENSE)
