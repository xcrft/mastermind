# Getting started

Install [Node.js 24 or later](https://nodejs.org/) and open a terminal in your
repository. The npm package includes the native binary.

## Set up a repository

```bash
npm install -g @xcraftmind/mastermind
```

Choose one command below. To preview it first, add `--dry-run --json`.
Check the selected clients, mining mode and profile access in `settings`.
The preview writes nothing.

For example, to connect clients without sharing a profile or recording
sessions, preview the settings with
`mastermind init --mining off --profile-access off --dry-run --json`.

| What you want | Run |
|---|---|
| Connect your clients on macOS or Linux | `mastermind init` |
| Connect on Windows | `mastermind init --mining off` |
| Connect without recording sessions or sharing your profile | `mastermind init --mining off --profile-access off` |
| Work locally without connecting a client | `mastermind init --client none` |

`init` builds an index and saves your choices in `.mastermind/setup.json`.
For each selected client it registers the `mmcg` MCP server and, with the
npm defaults, installs the skills and adds [project instructions](#the-workflow-block-in-claudemd-and-agentsmd).

Restart the client. Review its trust prompt and, where available, the hooks
in `/hooks`. To check the installation, run

```bash
mastermind status --json
mastermind doctor
```

`status` shows the index, client settings and sessions seen so far.
`doctor` tests whether the server can start and list its tools. Check the
client’s own MCP panel to confirm that the client connected.

If setup fails, fix the component named in the error and run `init` again.
It reuses the saved choices. A `degraded` Git profile refresh affects only
the optional observations from your commit history.

## Choose the clients

| Run | What `init` selects |
|---|---|
| Inside Claude Code or Codex | The active client, when its CLI is available |
| Outside an agent | The installed native clients. A terminal asks if it finds none |
| Unattended, with no clients installed | Local scaffold and index only |
| `--client claude`, `codex` or `all` | Only the clients you name |
| `--client none` | Local setup with no client integration |
| `--dry-run --json` | Show saved choices and planned steps without writing or starting a client |

Claude Code gets skills, named subagents and the workflow block in `CLAUDE.md`.
Codex gets the same skills and the block in `AGENTS.md`, without subagent
files. A fresh install uses the `core` skill profile. Run
`mastermind update --workflow-only --client claude --profile frontend` to
switch Claude Code to `frontend`. Substitute `codex` for the other client or
choose `core`, `security`, `lab` or `full` as the profile. Both `lab` and
`full` include the two [measured experiment skills](guides/lab.md).

## Choose mining and profile access

Mining looks for working preferences in your sessions. You can
[review each suggestion](guides/persona-hooks.md) before it affects future
prompts. To change a setting, rerun `mastermind init` with the option you
want and restart the client. Turning off mining also disables prompt
refinement. Choosing `--client none` disables both and turns off profile access.

| Option | Effect | Model calls |
|---|---|---|
| `--mining off` | No capture, and the managed miner stops | None from mining |
| `--mining capture` | Records local interaction evidence for later | None, unless the refiner is on |
| `--mining task` | The current agent proposes candidates, saved after the session ends cleanly. Default on macOS and Linux | No separate model. The extra context and tool calls count against the client's usage |
| `--mining on --provider native` | Capture plus bounded mining in a separate process | Each captured client's CLI and model |
| `--profile-access on` or `off` | On by default. Selected clients can read [filtered entries from your global profile](reference/persona.md#profile-access), including Git observations from other repositories | None |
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

Keep your own instructions outside the lines marked
`<!-- mastermind:workflow:begin ... -->` and `<!-- mastermind:workflow:end -->`.
On the next `init`, Mastermind replaces the text between them.
`--workflow off` skips this step.

| File on disk | What happens when you run `init` |
|---|---|
| Missing | Creates a project header and the managed block |
| Your own file without a block | Appends the block |
| Outdated or edited block | Backs up the file and replaces only the block |
| An unmarked `## Mastermind workflow` section | Replaces that section up to the next level 1 or 2 heading. Check the backup for edits to keep |

**Before using `--force`**, save any custom instructions. This option replaces
the entire scaffold file, including your own text. It can replace `CONTEXT.md`
too. It does not override client customizations.

Backups live under `.mastermind/`. For example, `AGENTS.md.mastermind-backup`
keeps the first copy and `AGENTS.md.mastermind-backup.latest` holds the most
recent subsequent copy. Compare these with the current file and move your
edits outside the block. The setup report lists the backup paths.

A marker counts only on its own line as a top-level HTML comment. Markers in
code examples, quotes, lists and open HTML elements stay untouched. If
`mastermind doctor` reports a missing or outdated block, check the markers
and rerun `init`.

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

```bash
mastermind update --dry-run --json
mastermind update
```

The preview is local. The update uses the original global or project npm
installation, refreshes the installed skills and checks the binary version.
Restart the client when it finishes.

If `mastermind doctor` reports an outdated block in `AGENTS.md` or `CLAUDE.md`,
run `mastermind init` in that repository. If a hook points to an executable
that moved, run `mastermind miner hooks setup --client claude --project-root . --write`.
Use `--client codex` for Codex.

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

The client root is `~/.claude` or `~/.codex`. The updater ignores `.DS_Store`,
`__pycache__` and `*.pyc`. To keep an edited skill, compare it with the
bundled copy the `Next:` line points to before `--move-aside`. A copy left in
`skills/` or `agents/` makes the client load two artifacts with one name.
`mastermind doctor --workflow --client all --json` checks the installed
workflows on their own.

If your updater lacks `--move-aside`, move each listed entry to a backup
directory outside `skills/` and `agents/`, then retry. Keep the originals
until you have checked the new installation.

### Native processes during an update

Sessions started by the npm launchers keep running on their current version.
New sessions use the update. Each launcher runs a private copy under
`~/.mastermind/runtimes/v1/` so npm can replace files in `node_modules`.
The copy depends on the platform, package version and binary digest.

Launchers keep every active copy and the two newest inactive copies for
each platform. They retry failed cleanup on later launches. **Leave this
directory alone while sessions are running.**

| Symptom | What to do |
|---|---|
| A command fails to start during an update | Wait for npm to finish and retry |
| A cache path, permission or integrity check fails | Fix the reported problem before retrying. The launcher stops instead of running an unchecked copy |
| Windows says the binary in `node_modules` is in use | Stop sessions using that binary, retry the update and check the registration below |

### Move existing direct-native registrations to the launcher

If an MCP registration points directly at a binary inside `node_modules`,
switch it to the package launcher. From your project, preview the entry
for your client and scope. Check it before running the line with `--write`.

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

## Which options call a model

Indexing, queries, Lens and export run locally without a model. The options
below make separate model calls.

| Option | What the model receives |
|---|---|
| `--mining on` or `--refiner on` | The selected provider receives captured episodes or prompts |
| `mastermind miner profile . --deep` | Claude receives sampled lines of code and commit messages |
| `--draft-with claude` | Claude Code can read your project and draft setup files |
| [Native task execution and review](reference/task-runtime.md) | Claude Code receives the task instructions or review material |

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
