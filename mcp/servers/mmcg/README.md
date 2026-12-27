---
name: mmcg
description: Index a local repository and query its symbols, calls, imports and documentation from the command line or an MCP client.
metadata:
  version: 5.3.2
  authors:
    - mastermind
  tags:
    - mmcg
    - codegraph
    - python
    - typescript
    - javascript
    - vue
    - rust
    - csharp
    - go
    - java
    - php
    - cpp
  transport: stdio
  source: this repository
---

# mmcg (Mastermind Codegraph)

`mmcg` builds a SQLite index of your code. Use it to look up definitions,
find callers or check which tests might be affected by a change. These
commands run locally without a model.

The parser supports Python and type stubs, TypeScript/TSX, JavaScript/JSX,
Vue SFC script blocks, Rust, C#, Go, Java, PHP and C/C++.

## Install

With Rust 1.96 or later, run

```bash
cargo install mmcg --locked
mmcg --version
```

SQLite and tree-sitter are bundled. If you also want the `mastermind`
command and client workflows, install the
[npm package](https://www.npmjs.com/package/@xcraftmind/mastermind) with Node.js 24 or later.

## Index and review

Run these commands in a Git repository. Replace `charge` with a function
in your code and `main` with the branch you want to compare against.

```bash
mmcg index .
mmcg query callers charge
mmcg impact --since main
mmcg ui --since main
```

Open the URL printed by `ui` to review the diff in Lens. The index lives
in `.mastermind/mmcg.db`. Run `mmcg index .` again after edits or leave
`mmcg watch` running. Use `mmcg index . --force` if a tool changed files
without updating their modification times.

| Task | Command |
|---|---|
| Show the project structure | `mmcg map .` |
| Look up a definition by name | `mmcg query search PaymentService` |
| Find code when you don’t know its name | `mmcg concept "payment retry handler" --top 10` |
| Look up a decision | `mmcg history "retry policy"` |
| Import compiler results | `mmcg enrich --scip index.scip` |
| Import facts from another tool | `mmcg enrich --facts facts.json` |

## Connect an agent

Preview the Claude Code registration, then apply it if the command and
arguments look right.

```bash
mmcg setup claude --scope user
mmcg setup claude --scope user --write
```

For [other clients](https://github.com/xcrft/mastermind/blob/main/docs/integrations/generic-mcp.md),
use `mmcg serve` over stdio. Structural queries can refresh the default index.
If you chose a custom index, refresh it yourself.

## Read the results

A caller match is a place to look. Two definitions can share a name, and
dynamic calls may be missing. Check the source before removing an apparently
unused symbol. The suggested tests still need to run.

If the CLI reports a stale index, run `mmcg index .` and repeat the query.
Lens opens the index read-only. `impact` refuses a stale source tree.

## Reference

- [CLI, index, limits and precision](https://github.com/xcrft/mastermind/blob/main/docs/reference/mmcg.md)
- [MCP tools](https://github.com/xcrft/mastermind/blob/main/docs/reference/mcp.md)
- [Concept search](https://github.com/xcrft/mastermind/blob/main/docs/reference/concept-search.md)
- [Task workflow](https://github.com/xcrft/mastermind/blob/main/docs/workflow.md)
- [Fact ingestion](https://github.com/xcrft/mastermind/blob/main/docs/fact-ingestion-sdk.md)
- [Contributing](https://github.com/xcrft/mastermind/blob/main/CONTRIBUTING.md)

License: [MIT](https://github.com/xcrft/mastermind/blob/main/LICENSE).
