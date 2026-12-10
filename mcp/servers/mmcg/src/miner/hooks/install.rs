//! Project-local native hook configuration. Setup never grants client trust.

use crate::bounded_fs::{
    self, AtomicWriteExpectation, BoundedReadError, ReadControl, RootCapability, StableFileIdentity,
};
use serde_json::{json, Value};
use std::error::Error;
use std::io::Read;
use std::path::{Path, PathBuf};

const CONFIG_MAX_BYTES: u64 = 1024 * 1024;
/// Seconds a client gives each hook, plus the refiner timeout for a prompt.
pub(super) const HOOK_TIMEOUT_SECS: u64 = 3;
/// No generated hook runs longer than this before its client stops it.
pub(super) const MAX_HOOK_SECS: u64 = HOOK_TIMEOUT_SECS + super::refiner::MAX_TIMEOUT_SECS;
const COMMON_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Stop",
    "SessionEnd",
    "PreCompact",
    "SubagentStart",
    "SubagentStop",
];

/// The comment that ends every handler setup writes for `client` in the
/// project at `project_text`. Removal and doctor find owned handlers by it.
pub(crate) fn registration_marker(client: &str, project_text: &str) -> String {
    marker(2, client, project_text)
}

/// The marker of handlers that named an absolute node and launcher path.
/// Setup replaces them, removal deletes them, and doctor still reads them.
pub(crate) fn legacy_registration_marker(client: &str, project_text: &str) -> String {
    marker(1, client, project_text)
}

fn marker(version: u8, client: &str, project_text: &str) -> String {
    format!(
        "# mastermind-persona-hook-v{version}:{client}:{}",
        crate::hex::sha256(project_text.as_bytes())
    )
}

/// The program every generated hook runs, looked up on the client's `PATH`.
pub(crate) const LAUNCHER_NAME: &str = "mastermind";

/// The shell command of every handler setup writes for `client`. It names no
/// path, so one settings file works on another machine, in a container and
/// after a Node update. The project comes from where the client says it is:
/// Claude Code exports `CLAUDE_PROJECT_DIR` to hooks, while Codex sets no such
/// variable and runs hooks in the session directory, which
/// [`owning_project`] maps back to the project. A missing launcher ends the
/// hook with status 0. A launcher that fails keeps its own status.
pub(crate) fn hook_command(client: &str, project_text: &str) -> String {
    let project_root = if client == "claude" {
        r#""${CLAUDE_PROJECT_DIR:-.}""#
    } else {
        "."
    };
    format!(
        "command -v {LAUNCHER_NAME} >/dev/null 2>&1 || exit 0; exec {LAUNCHER_NAME} miner hooks receive --client {client} --project-root {project_root} {}",
        registration_marker(client, project_text)
    )
}

/// The first `name` on `path` that a shell would run, or `None` when there is
/// no such file or an entry that depends on the working directory comes first.
pub(crate) fn program_on_path(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        let candidate = dir.join(name);
        if std::fs::metadata(&candidate).is_ok_and(|meta| runnable(&meta)) {
            return dir.is_absolute().then_some(candidate);
        }
    }
    None
}

fn runnable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// The directory that holds this client's hook registration for a hook that
/// ran in `start`: `start` or its closest ancestor whose hook file carries the
/// project's marker. A linked git worktree reads the hook file of its main
/// checkout, so that checkout counts as an ancestor. `start` itself when
/// nothing matches, as for a hook written with an explicit project path.
pub(super) fn owning_project(client: &str, start: &Path) -> PathBuf {
    let Some(relative) = hook_file(client) else {
        return start.to_path_buf();
    };
    let registered = |dir: &Path| {
        let Some(text) = dir.to_str() else {
            return false;
        };
        let Ok(Some(snapshot)) = read_snapshot(&dir.join(relative)) else {
            return false;
        };
        let contains = |marker: String| {
            snapshot
                .bytes
                .windows(marker.len())
                .any(|window| window == marker.as_bytes())
        };
        contains(registration_marker(client, text))
            || contains(legacy_registration_marker(client, text))
    };
    for dir in start.ancestors() {
        if registered(dir) {
            return dir.to_path_buf();
        }
        if let Some(main) = main_checkout(dir) {
            if registered(&main) {
                return main;
            }
        }
    }
    start.to_path_buf()
}

/// The main checkout a linked worktree at `dir` belongs to. Its `.git` file
/// reads `gitdir: <main>/.git/worktrees/<name>`.
fn main_checkout(dir: &Path) -> Option<PathBuf> {
    let mut link = String::new();
    std::fs::File::open(dir.join(".git"))
        .ok()?
        .take(4096)
        .read_to_string(&mut link)
        .ok()?;
    let git_dir = dir.join(link.strip_prefix("gitdir:")?.trim());
    let common = git_dir.parent()?.parent()?;
    if common.file_name()? != ".git" {
        return None;
    }
    // The marker names the canonical path, and the link may not.
    common.parent()?.canonicalize().ok()
}

fn hook_file(client: &str) -> Option<&'static str> {
    match client {
        "claude" => Some(".claude/settings.local.json"),
        "codex" => Some(".codex/hooks.json"),
        _ => None,
    }
}

struct Snapshot {
    root: RootCapability,
    target: PathBuf,
    bytes: Vec<u8>,
    identity: StableFileIdentity,
}

/// Prepare or apply the native project hook configuration. The caller owns the
/// independent capture grant; writing config does not approve profile claims.
pub(super) fn configure(
    client: &str,
    project_root: &Path,
    write: bool,
    remove: bool,
    refiner_timeout: Option<u64>,
    profile_delivery: bool,
) -> Result<Value, Box<dyn Error>> {
    if !cfg!(unix) {
        return Err("native hook command installation currently requires a Unix platform".into());
    }
    let (extra_event, documentation) = match client {
        "claude" => (
            "PostToolUseFailure",
            "https://code.claude.com/docs/en/hooks",
        ),
        "codex" => ("Interrupt", "https://learn.chatgpt.com/docs/hooks"),
        _ => return Err("hook client must be claude or codex".into()),
    };
    let relative = hook_file(client).expect("client was checked above");
    let project = project_root.canonicalize()?;
    if !project.is_dir() {
        return Err("hook project root must be an existing directory".into());
    }
    let project_text = project
        .to_str()
        .ok_or("hook project root must be valid UTF-8")?;
    let path = project.join(relative);
    let observed = read_snapshot(&path)?;
    let original = observed
        .as_ref()
        .map(|snapshot| crate::setup::parse_json_unique(&snapshot.bytes))
        .transpose()?
        .unwrap_or_else(|| json!({}));
    let mut config = original.clone();
    let command = hook_command(client, project_text);
    let handler = json!({
        "type": "command",
        "command": command,
        "timeout": HOOK_TIMEOUT_SECS,
    });
    let mut events = COMMON_EVENTS.to_vec();
    events.push(extra_event);
    if client == "claude" {
        events.push("PostModelSwitch");
    }
    let mut generated = serde_json::Map::new();
    for event in &events {
        let mut event_handler = handler.clone();
        event_handler["statusMessage"] = json!(match *event {
            "SessionStart" => "Mastermind: Record session start",
            "UserPromptSubmit" if refiner_timeout.is_some() && profile_delivery => {
                "Mastermind: Capture and refine prompt with task profile"
            }
            "UserPromptSubmit" if profile_delivery => {
                "Mastermind: Capture prompt and load task profile"
            }
            "UserPromptSubmit" if refiner_timeout.is_some() => {
                "Mastermind: Refine and capture user prompt"
            }
            "UserPromptSubmit" => "Mastermind: Capture user prompt",
            "PreToolUse" => "Mastermind: Record tool request",
            "PostToolUse" => "Mastermind: Record tool result",
            "PostToolUseFailure" => "Mastermind: Record tool failure",
            "Stop" if profile_delivery =>
                "Mastermind: Capture response and collect local candidates",
            "Stop" => "Mastermind: Record agent response",
            "SessionEnd" => "Mastermind: Record session end",
            "PostModelSwitch" => "Mastermind: Record model selection",
            "PreCompact" => "Mastermind: Record compaction boundary",
            "SubagentStart" => "Mastermind: Record subagent start",
            "SubagentStop" => "Mastermind: Record subagent completion",
            "Interrupt" => "Mastermind: Record interruption",
            _ => unreachable!("unsupported generated hook event"),
        });
        if *event == "UserPromptSubmit" {
            if let Some(timeout) = refiner_timeout {
                event_handler["timeout"] = json!(timeout + HOOK_TIMEOUT_SECS);
            }
        }
        generated.insert((*event).to_string(), json!([{ "hooks": [event_handler] }]));
    }
    let owned = [
        registration_marker(client, project_text),
        legacy_registration_marker(client, project_text),
    ];
    merge(&mut config, &owned, &generated, remove)?;
    let changed = config != original;
    let mut bytes = serde_json::to_vec_pretty(&config)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > CONFIG_MAX_BYTES {
        return Err("native hook configuration exceeds the 1 MiB limit".into());
    }
    if write && changed {
        replace(&path, observed.as_ref(), &bytes)?;
    }
    let mut limits: Vec<&str> = if client == "codex" {
        vec![
            "Capture starts only after the project layer and exact hook definitions are trusted in Codex /hooks.",
            "Hosted tools, opted-out tool paths, and write_stdin inputs have incomplete native hook coverage.",
            "SessionEnd and Interrupt do not cover subagents; no PostToolUseFailure event is documented.",
            "Existing hooks in other active config layers also run; this installer does not modify them.",
        ]
    } else {
        vec![
            "The client must load project-local settings and allow these hooks; managed settings can disable hooks.",
            "Stop does not fire on user interruption; no general Interrupt event is documented.",
            "Existing hooks in other active config layers also run; this installer does not modify them.",
        ]
    };
    limits.push(
        "Hooks run `mastermind` from the client's PATH and do nothing, without an error, where it is missing.",
    );
    let launcher_on_path = std::env::var_os("PATH")
        .and_then(|path| program_on_path(LAUNCHER_NAME, &path))
        .is_some();
    if !launcher_on_path && !remove {
        limits.push(
            "`mastermind` is not on this shell's PATH. Install it with `npm install -g @xcraftmind/mastermind`, or the hooks record nothing here.",
        );
    }
    Ok(json!({
        "schema": 1,
        "client": client,
        "scope": "project",
        "project_root": project,
        "config_path": path,
        "operation": if remove { "remove" } else { "install" },
        "changed": changed,
        "written": write && changed,
        "events": events,
        "hook_config": if remove { json!({}) } else { json!({"hooks": generated}) },
        "requires_client_trust": client == "codex" && !remove,
        "client_activation": if remove {
            "Reload the client configuration; capture revocation is handled separately."
        } else if client == "codex" {
            "Open /hooks in a trusted Codex project and review the generated definitions before enabling capture."
        } else {
            "Reload the client configuration and inspect /hooks in Claude Code."
        },
        "local_hooks_disabled": original.get("disableAllHooks").and_then(Value::as_bool) == Some(true),
        "platform": "unix",
        "coverage": "native_events_only",
        "purpose": "local capture, task profile context and optional prompt refinement; these hooks do not enforce action permissions",
        "launcher_on_path": launcher_on_path,
        "limits": limits,
        "documentation": documentation,
    }))
}

fn merge(
    config: &mut Value,
    owned: &[String],
    generated: &serde_json::Map<String, Value>,
    remove: bool,
) -> Result<(), Box<dyn Error>> {
    let object = config
        .as_object_mut()
        .ok_or("native hook configuration must be a JSON object")?;
    if !object.contains_key("hooks") {
        if remove {
            return Ok(());
        }
        object.insert("hooks".into(), json!({}));
    }
    let hooks = object
        .get_mut("hooks")
        .and_then(Value::as_object_mut)
        .ok_or("native hooks must be a JSON object")?;
    let mut empty_events = Vec::new();
    let mut removed_owned_handler = false;
    for (event, groups) in hooks.iter_mut() {
        let groups = groups
            .as_array_mut()
            .ok_or("native hook event must contain an array of matcher groups")?;
        let mut empty_groups = Vec::new();
        let mut removed_from_event = false;
        for (index, group) in groups.iter_mut().enumerate() {
            let group = group
                .as_object_mut()
                .ok_or("native hook matcher group must be an object")?;
            let handlers = group
                .get_mut("hooks")
                .and_then(Value::as_array_mut)
                .ok_or("native hook matcher group must contain a hooks array")?;
            if handlers.iter().any(|handler| !handler.is_object()) {
                return Err("native hook handler must be an object".into());
            }
            let before = handlers.len();
            handlers.retain(|handler| {
                !(handler.get("type").and_then(Value::as_str) == Some("command")
                    && handler
                        .get("command")
                        .and_then(Value::as_str)
                        .is_some_and(|command| {
                            owned.iter().any(|marker| command.ends_with(marker))
                        }))
            });
            removed_from_event |= before != handlers.len();
            if before != handlers.len() && handlers.is_empty() && group.len() == 1 {
                empty_groups.push(index);
            }
        }
        for index in empty_groups.into_iter().rev() {
            groups.remove(index);
        }
        removed_owned_handler |= removed_from_event;
        if groups.is_empty() && removed_from_event {
            empty_events.push(event.clone());
        }
    }
    for event in empty_events {
        hooks.remove(&event);
    }
    if !remove {
        for (event, groups) in generated {
            hooks
                .entry(event.clone())
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or("native hook event must contain an array")?
                .extend(groups.as_array().expect("generated hook groups").clone());
        }
    }
    if hooks.is_empty() && removed_owned_handler {
        object.remove("hooks");
    }
    Ok(())
}

fn read_snapshot(path: &Path) -> Result<Option<Snapshot>, Box<dyn Error>> {
    let (root, target) = match bounded_fs::open_file_target(path) {
        Ok(value) => value,
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => {
            return Err(format!("cannot open native hook configuration: {error:?}").into())
        }
    };
    match bounded_fs::read_regular_file_with_capability(
        &root,
        &target,
        CONFIG_MAX_BYTES,
        CONFIG_MAX_BYTES,
        ReadControl::default(),
    ) {
        Ok(file) => Ok(Some(Snapshot {
            root,
            target,
            bytes: file.bytes,
            identity: file.identity,
        })),
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(format!("cannot read native hook configuration: {error:?}").into()),
    }
}

fn replace(path: &Path, observed: Option<&Snapshot>, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    if let Some(observed) = observed {
        let current = bounded_fs::read_regular_file_expected(
            &observed.root,
            &observed.target,
            CONFIG_MAX_BYTES,
            CONFIG_MAX_BYTES,
            ReadControl::default(),
            Some(observed.identity),
        )
        .map_err(|error| format!("native hook configuration changed: {error:?}"))?;
        if current.bytes != observed.bytes {
            return Err("native hook configuration changed concurrently".into());
        }
        #[cfg(unix)]
        let mode = observed.identity.attributes() as u32 & 0o777;
        #[cfg(not(unix))]
        let mode = 0o600;
        return bounded_fs::write_atomic_regular_file_expected_with_capability_mode(
            &observed.root,
            &observed.target,
            bytes,
            mode,
            AtomicWriteExpectation::File(observed.identity),
        )
        .map_err(|error| format!("native hook configuration write failed: {error:?}").into());
    }
    let (root, target) = bounded_fs::prepare_file_target(path)
        .map_err(|error| format!("cannot prepare native hook configuration: {error:?}"))?;
    let missing = bounded_fs::inspect_absent_path(&root, &target, ReadControl::default())
        .map_err(|error| format!("cannot inspect native hook configuration: {error:?}"))?
        .ok_or("native hook configuration changed concurrently")?;
    bounded_fs::write_atomic_regular_file_expected_with_capability_mode(
        &root,
        &target,
        bytes,
        0o600,
        AtomicWriteExpectation::Missing(missing),
    )
    .map_err(|error| format!("native hook configuration write failed: {error:?}").into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn register(client: &str, dir: &Path, marker: String) {
        let file = dir.join(hook_file(client).unwrap());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let command = format!("command {marker}");
        let config =
            json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": command}]}]}});
        std::fs::write(file, config.to_string()).unwrap();
    }

    fn project() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (temp, root)
    }

    #[test]
    fn the_project_is_the_closest_directory_that_holds_its_registration() {
        let (_temp, root) = project();
        let nested = root.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        let text = root.to_str().unwrap();
        for (client, marker) in [
            ("claude", registration_marker("claude", text)),
            ("codex", legacy_registration_marker("codex", text)),
        ] {
            register(client, &root, marker);
            assert_eq!(owning_project(client, &nested), root, "{client}");
            assert_eq!(owning_project(client, &root), root, "{client}");
        }
    }

    #[test]
    fn a_registration_of_another_client_or_directory_does_not_count() {
        let (_temp, root) = project();
        let nested = root.join("a");
        std::fs::create_dir_all(&nested).unwrap();
        // The marker belongs to the client, and to the directory it names.
        register(
            "claude",
            &root,
            registration_marker("codex", root.to_str().unwrap()),
        );
        assert_eq!(owning_project("claude", &nested), nested);
        register(
            "claude",
            &root,
            registration_marker("claude", "/somewhere/else"),
        );
        assert_eq!(owning_project("claude", &nested), nested);
        // Nothing registered: the directory the caller named stands.
        assert_eq!(owning_project("codex", &nested), nested);
        assert_eq!(owning_project("unknown", &nested), nested);
    }

    #[test]
    fn a_linked_worktree_belongs_to_the_checkout_whose_hooks_it_reads() {
        let (_temp, root) = project();
        let main = root.join("main");
        let worktree = root.join("linked/work");
        std::fs::create_dir_all(main.join(".git/worktrees/work")).unwrap();
        std::fs::create_dir_all(worktree.join("src")).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/work").display()),
        )
        .unwrap();
        register(
            "codex",
            &main,
            registration_marker("codex", main.to_str().unwrap()),
        );
        assert_eq!(owning_project("codex", &worktree.join("src")), main);
        // A gitdir that is not a worktree of a `.git` directory is ignored.
        std::fs::write(worktree.join(".git"), "gitdir: /etc/elsewhere\n").unwrap();
        assert_eq!(
            owning_project("codex", &worktree.join("src")),
            worktree.join("src")
        );
    }

    #[test]
    fn the_launcher_is_the_first_runnable_program_on_an_absolute_path_entry() {
        let (_temp, root) = project();
        let (first, second, empty) = (root.join("first"), root.join("second"), root.join("empty"));
        for dir in [&first, &second, &empty] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let write = |dir: &Path, mode: u32| {
            let file = dir.join(LAUNCHER_NAME);
            std::fs::write(&file, "x").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // A file without the execute bit is not what `sh` runs.
        write(&first, 0o644);
        write(&second, 0o755);
        let path = std::env::join_paths([&empty, &first, &second]).unwrap();
        assert_eq!(
            program_on_path(LAUNCHER_NAME, &path),
            Some(second.join(LAUNCHER_NAME))
        );
        let missing = std::env::join_paths([&empty, &first]).unwrap();
        assert_eq!(program_on_path(LAUNCHER_NAME, &missing), None);
    }

    #[test]
    fn the_command_is_the_same_text_for_every_event_and_names_the_project_by_marker_only() {
        let claude = hook_command("claude", "/repo");
        assert_eq!(
            claude,
            format!(
                "command -v mastermind >/dev/null 2>&1 || exit 0; exec mastermind miner hooks receive --client claude --project-root \"${{CLAUDE_PROJECT_DIR:-.}}\" {}",
                registration_marker("claude", "/repo")
            )
        );
        let codex = hook_command("codex", "/repo");
        assert!(
            codex.contains("--client codex --project-root . #"),
            "{codex}"
        );
        assert!(!codex.contains("CLAUDE_PROJECT_DIR"));
        assert!(!claude.contains("/repo"));
    }
}
