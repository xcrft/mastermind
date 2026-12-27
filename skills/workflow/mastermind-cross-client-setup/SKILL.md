---
name: mastermind-cross-client-setup
description: Use when installing Mastermind in Claude Code, Cursor, Codex, Continue or another client, or fixing its MCP setup. Not for using Mastermind once installed. Covers project or user scope, previews, updates, removal and doctor checks.
metadata:
  version: 0.2.2
  authors: [mastermind]
  tags: [workflow, mcp, setup]
---

# Set up a Mastermind client

Use the built-in adapter. Edit a client configuration by hand only if the
adapter reports that it cannot handle the request.

## Install the workflow

Claude Code and Codex can use the workflow skills independently of MCP.
Claude Code also gets subagents. If the user asked for the workflow, run
these commands for the selected client. Replace `codex` with `claude` or
`all` as needed.

```bash
mastermind install --client codex
mastermind doctor --workflow --client codex
```

Check that Mastermind owns the installed files and that the SHA-256 hashes
match the files in the package.

## Register the MCP server

1. From the repository root, preview the requested registration. Pick the
   client's scope from the request. Codex only supports user scope.

   | Client | Example preview |
   |---|---|
   | Codex | `mastermind setup codex --scope user --root .` |
   | Claude Code | `mastermind setup claude --scope project --root .` |
   | Cursor | `mastermind setup cursor --scope project --root .` |
   | Continue | `mastermind setup continue --scope project --root .` |
   | Other JSON client | `mastermind setup generic --scope project --root . --config ./mcp.json` |

   Continue uses a separate `mastermind.yaml`. For `generic`, pass the
   actual configuration path. For removal, include `--remove` in the preview.

2. Share only the redacted summary. Keep existing configuration, environment
   values, unknown fields and subprocess output private.

3. If the preview matches what the user authorized, repeat the same command
   with `--write`. Preserve unrelated servers and settings. Only use
   `--force` after explaining that Mastermind will back up and replace or
   remove a customized entry. You still need `--write`.

4. Run `mastermind doctor .` from the same root. Report the configuration
   check and the handshake with the current binary separately. Never run
   a command from client configuration.

   A new project can have a valid configuration and no index. In that case
   `doctor` skips the handshake and exits with an error. Run
   `mastermind index .` and repeat `mastermind doctor .`.

Stop if the configuration is malformed or has duplicate entries, the scope
is unsupported, or the native CLI is missing. Also stop for symlinks,
unsafe paths or concurrent edits.
