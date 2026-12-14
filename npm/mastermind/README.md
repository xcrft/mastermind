# @xcraftmind/mastermind

[![npm version 5.1.3](https://img.shields.io/badge/npm-v5.1.3-CB3837?logo=npm)](https://www.npmjs.com/package/@xcraftmind/mastermind)
[![CI status](https://github.com/xcrft/mastermind/actions/workflows/ci-mmcg.yml/badge.svg)](https://github.com/xcrft/mastermind/actions/workflows/ci-mmcg.yml)
[![MIT license](https://img.shields.io/badge/license-MIT-4f46e5.svg)](https://github.com/xcrft/mastermind/blob/main/LICENSE)

Mastermind indexes your code and documentation locally, gives coding agents
that context over MCP and prompt hooks, and checks a task's evidence before the
task counts as done. This package ships the prebuilt native binary as both
`mastermind` and `mmcg`, plus the workflow skills for Claude Code and Codex. It
indexes source code, Markdown and Vue SFC script blocks.

## Quick start

You need Node.js 24 or later, and no Rust toolchain. Run this inside your
repository:

```bash
npm install -g @xcraftmind/mastermind
mastermind init
mastermind status --json
```

`init` sets up the clients it finds, indexes the repository and saves its
choices in `.mastermind/setup.json`. Restart the client afterwards and review
the hook definitions in `/hooks`.

| Command | Purpose |
|---|---|
| `mastermind update` | Updates in the existing npm scope and refreshes the installed workflows. `--dry-run` previews with no network calls |
| `mastermind ui --since main` | Opens the read-only review UI against a Git baseline |
| `mastermind --help` | Setup and project commands |
| `mmcg --help` | The complete native CLI |

| Platform | Support |
|---|---|
| macOS arm64 or x64 | Native tools, hooks and managed mining |
| Linux arm64 or x64, glibc or musl | Native tools, hooks and managed mining |
| Windows arm64 or x64 | Local indexing and client setup with `--mining off`. No native hooks or managed mining |

npm selects the binary for the Node.js architecture. On Windows ARM64, use
ARM64 Node.js to run natively. An x64 Node.js install selects the x64 binary.

The platform binaries are separate packages, listed in the
[package manifest](https://github.com/xcrft/mastermind/blob/main/npm/mastermind/package.json).

## Native runtime storage and updates

Both npm launchers run a short native preparation process, then execute an
immutable native copy under `~/.mastermind/runtimes/v1/`, outside `node_modules`.
This works on every supported platform. Each copy is bound to the platform
package, version and native file digest. Operating-system shared locks keep
active copies, including those used by native background workers, out of
automatic cleanup. Each launch keeps all active copies and the two newest
inactive copies per platform.

Sessions started through these launchers keep running during npm updates. New
sessions use the updated installation. A new launch can still overlap package
replacement during preparation. If it fails, finish the update and retry the
launch. Unsafe paths, damaged copies and permission failures stop startup with an
error instead of running a long-lived command from the npm installation.

The first Windows upgrade may need old MCP sessions stopped once because older
launchers run the executable inside `node_modules`. Existing direct-native MCP
registrations need migration too. Preview the appropriate `mastermind setup`
command, then apply it with `--write`. If setup reports a customized entry,
review it before using `--write --force`, which saves a backup and replaces the
`mmcg` entry. See [update and migration steps](https://github.com/xcrft/mastermind/blob/main/docs/getting-started.md#native-processes-during-an-update).

## Documentation

| Guide | Covers |
|---|---|
| [Getting started](https://github.com/xcrft/mastermind/blob/main/docs/getting-started.md) | Setup, clients, mining modes, updates and removal |
| [Workflow](https://github.com/xcrft/mastermind/blob/main/docs/workflow.md) | Scope, checks, review and completion |
| [Persona hooks](https://github.com/xcrft/mastermind/blob/main/docs/guides/persona-hooks.md) | Capture, candidate review and the optional separate miner |
| [Other MCP clients](https://github.com/xcrft/mastermind/blob/main/docs/integrations/generic-mcp.md) | Cursor, Continue and any stdio MCP client |
| [CLI and index](https://github.com/xcrft/mastermind/blob/main/docs/reference/mmcg.md) | Native commands and language coverage |
| [MCP tools](https://github.com/xcrft/mastermind/blob/main/docs/reference/mcp.md) | The MCP server and its tools |

Cargo package: [mmcg](https://crates.io/crates/mmcg).
License: [MIT](https://github.com/xcrft/mastermind/blob/main/LICENSE).
