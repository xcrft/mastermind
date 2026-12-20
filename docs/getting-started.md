# Getting started

At the end of this guide your repository is indexed, Claude Code or Codex is
connected to it, and the Mastermind workflows are installed. It takes a few
minutes, mostly for the first index.

## Set up a repository

1. Install the package with Node.js 24 or later, then set up the repository
   from its root:

   ```bash
   npm install -g @xcraftmind/mastermind
   mastermind init
   ```

   For each selected client, `init` writes the workflow block, registers the
   `mmcg` MCP server, installs the bundled skills, turns on profile access and
   task mining, and indexes the repository. It saves these choices in
   `.mastermind/setup.json`, and a repeated `init` reuses them. If a component
   fails, `init` names it, and you run `init` again after the fix. A failed
   refresh of the optional Git observations for your profile only marks that
   part `degraded`.

2. Restart the client, accept its trust prompt and review the hooks in
   `/hooks`. Mastermind can't grant client trust for you.

3. Check the result with `mastermind status --json` and `mastermind doctor`.
   `status` shows the index, the client configuration and the sessions it has
   seen. `doctor` checks the setup and the MCP handshake, but only the client
   itself shows a live connection.

## Choose the clients

| Run | What `init` selects |
|---|---|
| Inside Claude Code or Codex | The active client, when its CLI is available |
| Outside an agent | The installed native clients. A terminal asks if it finds none |
| Unattended, with no clients installed | Local scaffold and index only |
| `--client claude`, `codex` or `all` | Those clients, with profile access and task mining |
| `--client none` | Local setup with no client integration |
| `--dry-run --json` | The saved choices and the planned steps, with no writes and no client calls |

Claude Code gets skills, named subagents and the workflow block in `CLAUDE.md`.
Codex gets the same skills and the block in `AGENTS.md`, without subagent
files. A fresh install uses the `core` skill profile. Run
`mastermind update --workflow-only --client claude --profile frontend` to
switch Claude Code to `frontend`. Substitute `codex` for the other client or
choose `core`, `security`, `lab` or `full` as the profile. Both `lab` and
`full` include the two [measured experiment skills](guides/lab.md).

## Choose mining and profile access

Mining turns your sessions into proposed working preferences, and nothing
becomes an active habit until you review it in
[persona hooks](guides/persona-hooks.md). To change one choice and keep the
others, run `init` with only that option, then restart the client.

| Option | Effect | Model calls |
|---|---|---|
| `--mining off` | No capture, and the managed miner stops | None from mining |
| `--mining capture` | Records local interaction evidence for later | None, unless the refiner is on |
| `--mining task` | The current agent proposes candidates, saved after the session ends cleanly. Default on macOS and Linux | No separate model. The extra context and tool calls count against the client's usage |
| `--mining on --provider native` | Capture plus bounded mining in a separate process | Each captured client's CLI and model |
| `--profile-access on` or `off` | Lets the selected clients read this project's view of your profile. On by default | None |
| `--refiner on --provider native` | Rewrites your prompts through the client that captured them. Needs `--mining capture`, `task` or `on` | Extra calls, outside the miner budget |
| `--workflow on` or `off` | Whether `init` installs the bundled workflows. On through npm, off for a cargo-built `mmcg init`. `--no-global` is the same as `off` | None |
| `--draft-with claude` | Claude drafts the new scaffold documents and may edit files | Claude |
| `--seed-style` | Seeds your profile from this repository's authored Git history | None |
| `--no-index` | Skips this index refresh | None |
| `--force` | Replaces the scaffold documents, `CONTEXT.md` included, and keeps an oldest and a latest backup of each overwritten file under `.mastermind/`. Client customizations stay protected | None |

`mastermind init --help` lists every option, including the task runtime budgets
in [task runtime](reference/task-runtime.md). `mmcg --help` lists the full
native command set.

## The workflow block in CLAUDE.md and AGENTS.md

`init` keeps its instructions between `<!-- mastermind:workflow:begin ... -->`
and `<!-- mastermind:workflow:end -->`. `--workflow off` writes no block, and
`mastermind doctor` warns when a saved client's block is missing or from another
version.

| File state | What `init` does |
|---|---|
| Missing | Writes a project header for you to fill in, then the block |
| Present, no block | Appends the block. Your text stays |
| Older block, or a block edited by hand | Replaces only the block and keeps a backup under `.mastermind/`. Run `init` after each update |
| Unmarked `## Mastermind workflow` section from a 3.x `init` | Replaces that section, up to the next `#` or `##` heading, with the block. Keeps the old file as `.mastermind/CLAUDE.md.mastermind-backup` or `.mastermind/AGENTS.md.mastermind-backup` and warns. Copy back anything you changed in that section. A later overwrite also writes `.mastermind/<file>.mastermind-backup.latest` and leaves the oldest file as it is. Markers shown inside a CommonMark fenced or indented code block, a list item, a blockquote, a larger HTML element, inline code, a link, an autolink, or an image are not treated as the managed block. A marker is live only when it is a top-level HTML comment in its document block, and a standalone comment on its line, with nothing else on that line except whitespace. A line-start marker after an HTML element, including a void tag or a same-line open and close, stays live even without a blank line. A marker after a mismatched closer stays inside the still-open element and is not live. `init` adds those backup names to `.mastermind/.gitignore` if a team file is already there, and keeps that file's existing line endings |
| Any state, with `--force` | Replaces the whole file and keeps an oldest and a latest backup under `.mastermind/`. The default report names those copies. A hard link already present at the oldest path is kept, and the file it points to is not rewritten. An empty `.latest` file is an error |

## Register MCP without init

`setup` previews the change. Use `--write` to apply it or `--remove --write`
to remove the registration. Both keep unrelated entries. Replacing a
customized entry also requires `--force`. Save any custom settings you need
before replacing it. Mastermind backs up files it edits directly under
`~/.mastermind/setup-backups/`. The Codex and Claude Code CLIs manage their
own user registrations.

| Client | Command | Where it goes |
|---|---|---|
| Claude Code, user scope (default) | `mastermind setup claude --scope user` | Native `claude mcp` registration |
| Claude Code, project scope | `mastermind setup claude --scope project --root .` | The repository's `.mcp.json` |
| Codex, user scope only | `mastermind setup codex --scope user` | `codex mcp add` creates or replaces `[mcp_servers.mmcg]` in `~/.codex/config.toml` by default. Setup checks that the saved entry is enabled. |
| Cursor, Continue, any JSON client | See [other MCP clients](integrations/generic-mcp.md) | |

If Codex reports `invalid transport` for `mcp_servers.mmcg`, a project may
have tool rules for a missing user registration. Run
`mastermind setup codex --scope user --profile-client codex` to preview the
repair, then repeat with `--write`. Setup runs the Codex commands from your
home directory so project rules cannot block the repair. If you set
`CODEX_HOME`, use an absolute path. Check the effective entry inside the
project with `codex mcp get mmcg`.

If you use mise, start the npm launcher through the Node major version path,
for example `~/.local/share/mise/installs/node/24/bin/node`. When this path resolves to the running
Node binary in the matching version directory, setup keeps it in the MCP
entry. The entry then follows patch updates. The npm package itself must
also stay at the registered path.

Capture hooks and workflow skills have their own commands:
`mastermind miner hooks setup --client claude --project-root . --write` and,
from npm only, `mastermind install --client claude`.

## Update

Run `mastermind update`, then restart the client. It updates the package in the
npm scope it can prove, global or project, refreshes the installed workflows and
checks the binary version and the workflow files. Project hooks run `mastermind`
from the client's `PATH`, so repositories don't need another `init`. Hooks that
an older release wrote name an absolute launcher path. Run
`mastermind miner hooks setup --client claude --project-root . --write` in each
project to replace them, and the same with `--client codex`.

| Option or condition | Behavior |
|---|---|
| `--dry-run --json` | Local read-only plan, with no network calls and no install |
| `--workflow-only` | Refreshes workflows from the current package. Run it once if you upgraded with npm directly |
| `--client claude`, `codex` or `all` | Picks the clients. By default the installed ownership manifests decide |
| `--profile core`, `frontend`, `security`, `lab` or `full` | Changes the workflow profile. By default each installed profile stays |
| A workflow entry you edited, linked or that Mastermind didn't install | Never overwritten. The update stops before any write, lists every such entry with its kind and path, and prints one `Next:` step |
| `--move-aside` | Moves each listed entry to `<client root>/.mastermind-preserved/<time>/<kind>/<name>`, where `<kind>` is `edited`, `linked`, `unowned` or `unsupported_entry`, then installs the bundled copies |
| npx, manual or unknown install | Returns `manual_required` with the steps to do by hand |
| Failure after a step | Reports a partial result with recovery steps |

The client root is `~/.claude` or `~/.codex`, and `.DS_Store`, `__pycache__` and
`*.pyc` files don't count as edits. To keep an edited skill, compare it with the
bundled copy the `Next:` line points to before `--move-aside`. A copy left in
`skills/` or `agents/` makes the client load two artifacts with one name.
`mastermind doctor --workflow --client all --json` checks the installed
workflows on their own.

The first update from 4.0.x still runs the 4.0.x updater, which has no
`--move-aside` and stops at the first edited, linked or unowned entry. Move that
entry out of `~/.claude/skills`, `~/.claude/agents` or `~/.codex/skills` and run
`mastermind update` again until it finishes:

```bash
mkdir -p ~/.claude/.mastermind-preserved
mv ~/.claude/skills/mastermind-task-planning ~/.claude/.mastermind-preserved/
```

### Native processes during an update

The npm `mastermind` and `mmcg` launchers run a short native preparation process,
then start the command from an immutable copy under
`~/.mastermind/runtimes/v1/`. This applies on macOS, Linux and Windows. The copy
is bound to the installed platform package, its version and the native file's
SHA-256 digest. Long-running MCP servers and their native background workers
hold operating-system shared locks on their copies, so an npm update can replace
`node_modules` while those sessions keep running. A new session uses the updated
installation.

Preparation also removes inactive copies, keeping every active copy and the two
newest inactive copies per platform. Locks are released when a process exits,
including after a crash. Cleanup reports files it could not remove and retries
on later launches. Do not remove runtime files by hand while sessions use them.

A launch can still overlap npm replacing the installation during its short
preparation step. If that launch fails, wait for the update to finish and run it
again. Unsafe cache paths, damaged copies and permission failures stop startup
with an error. Fix the reported path or permissions before retrying. The launcher
does not continue by running a long-lived command from `node_modules`.

### Move existing direct-native registrations to the launcher

On the first Windows upgrade, stop MCP sessions started by an older release if
npm reports that the old executable is in use, then retry the update. Those
processes still use the executable inside `node_modules`.

Existing MCP registrations that point straight to a native executable also need
the package launcher. From your repository root, preview the entry for each
client and scope you use, then apply it. For example:

```bash
mastermind setup claude --scope user
mastermind setup claude --scope user --write
mastermind setup codex --scope user
mastermind setup codex --scope user --write
```

For Claude project scope, use `--scope project --root .`. The preview shows the
command and arguments setup will write. If setup reports a customized entry,
compare it with your saved configuration before adding `--write --force`.
That option replaces the `mmcg` entry, including custom arguments and
environment settings. For Codex, use setup directly. Removing the old entry
first can break projects that have tool rules for `mmcg`.
Restart the client and run `mastermind doctor` to check the registration and MCP
handshake. Later updates preserve sessions started through the package launcher.

## Other installation methods

| Method | Commands | Needs |
|---|---|---|
| Project npm | `npm install -D @xcraftmind/mastermind`, then `npx mastermind init` | Node.js 24+ |
| Cargo from crates.io | `cargo install mmcg --locked`, then `mmcg init --workflow off` | Rust 1.96+ |
| Source checkout | `cargo install --path mcp/servers/mmcg --locked` in the checkout, then `mmcg init --workflow off` in your repository | Rust 1.96+ |

Cargo installs only the native `mmcg` binary, without the workflow bundle and
without `update`, `install`, `list` or `doctor --workflow`. On Windows you get
local indexing and client setup with `--mining off`, but no native hooks and no
managed miner.

## Where things are stored

| Location | Contents |
|---|---|
| `.mastermind/setup.json` | The saved project choices. It grants no permission by itself |
| `.mastermind/mmcg.db` | Code and documentation index, rebuildable from the files |
| `.mastermind/tasks/` | Specs, checks, execution, audit and review records, and `_lessons.md` with reusable lessons |
| `CONTEXT.md` | Project decisions you maintain |
| `~/.mastermind/runtimes/v1/` | Private immutable npm native copies, active-process locks and automatic inactive cleanup |
| `~/.mastermind/` | Optional personal profile (`style.db` and a readable `style.md`), capture journal and worker records |

`init` writes `.mastermind/.gitignore`, so your own `.gitignore` needs no
`.mastermind/` line. To commit task contracts and executor reports, for review
or the [GitHub audit Action](github-action.md#commit-task-evidence), uncomment
its `!tasks` lines.

Indexing, queries, Lens and export make no model calls. Separate model requests
come only from `--mining on` and the refiner, which send captured episodes or
prompts to the selected provider, from `--draft-with claude`, and from native
task execution and review, which run Claude Code when you start them.

## Remove from a project

In the project root, `mastermind uninstall` shows the plan and
`mastermind uninstall --force` applies it. Copy `.mastermind/tasks/` first if
you need the task records.

| Removed | Kept |
|---|---|
| Hooks, capture grant, worker and profile access of each client in this project | `CONTEXT.md`, `CLAUDE.md` and `AGENTS.md`, including the workflow block |
| `.mastermind/`, with the task records | Workflow skills and agents in `~/.claude` and `~/.codex`, which other projects use |
| The Claude entry in the project `.mcp.json` | Other clients' MCP entries and `~/.mastermind/` |

`--scope all` also removes the global Claude registration. Remove the Codex
registration with `mastermind setup codex --remove --write`.
