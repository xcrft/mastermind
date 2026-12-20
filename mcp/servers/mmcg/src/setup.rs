//! `mastermind setup claude` — MCP-config registrar.
//!
//! Registers mmcg with Claude Code. Two scopes:
//!   - user (global, default): `claude mcp add --scope user` → `~/.claude.json`,
//!     the file Claude Code reads for global servers. It ignores
//!     `~/.claude/.mcp.json`.
//!   - project (`--project .`): writes `<root>/.mcp.json`, merging into an
//!     existing `mcpServers` object without clobbering others (see `run_claude`).
//!
//! Safe by default: prints what it will do and exits unless `--write`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const CONFIG_MAX_BYTES: usize = 2 * 1024 * 1024;
pub const PROCESS_OUTPUT_MAX_BYTES: usize = 64 * 1024;
pub const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
const PROCESS_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);
const PROCESS_PIPE_CLEANUP_GRACE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Client {
    Claude,
    Cursor,
    Codex,
    Continue,
    Generic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Project,
    User,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub client: Client,
    pub scope: Scope,
    pub root: PathBuf,
    pub config: Option<PathBuf>,
    pub write: bool,
    pub remove: bool,
    pub force: bool,
}

/// Register the selected MCP audience without granting it profile access.
/// `None` preserves the ordinary setup contract. A previously canonical entry
/// with no environment can acquire this one explicit value without `force`;
/// a different audience or other customized settings retain overwrite protection.
pub fn run_with_profile_client(
    request: &Request,
    mmcg_binary: &Path,
    profile_client: Option<&str>,
) -> Outcome {
    if profile_client.is_some_and(|client| !crate::miner::access::valid_client_id(client)) {
        return finish_error(
            request,
            "unresolved",
            operation(request),
            &json!({}),
            "invalid_profile_client",
        );
    }
    if let Err(class) = validate_request(request) {
        return finish_error(request, "unresolved", operation(request), &json!({}), class);
    }
    let mut entry = match mmcg_entry(mmcg_binary) {
        Ok(entry) => entry,
        Err(class) => {
            return finish_error(request, "unresolved", operation(request), &json!({}), class)
        }
    };
    if let Some(client) = profile_client {
        entry["env"] = json!({"MMCG_PROFILE_CLIENT": client});
    }
    match (request.client, request.scope) {
        (Client::Claude | Client::Codex, Scope::User) => run_native(request, &entry),
        (Client::Continue, _) => match target_for(request) {
            Ok(target) => run_continue(request, &target, &entry),
            Err(class) => finish_error(request, "unresolved", operation(request), &entry, class),
        },
        _ => match target_for(request) {
            Ok(target) => run_json(request, &target, &entry),
            Err(class) => finish_error(request, "unresolved", operation(request), &entry, class),
        },
    }
}

/// The only automatic migration is the exact default entry lacking the new
/// audience. In particular an empty/custom environment is not discarded.
fn profile_base_entry(entry: &Value) -> Option<Value> {
    registration_profile_client(entry).ok().flatten()?;
    let mut base = entry.clone();
    base.as_object_mut()?.remove("env");
    Some(base)
}

/// Whether the saved entry already is the one setup would write. Without
/// `--profile-client`, an entry that names only the profile audience for the
/// client that owns this config file counts as current, so plain `setup`
/// keeps what `init` wrote. A valid audience for a different client is not
/// current.
fn json_entry_is_current(existing: &Value, entry: &Value, expected_client: &str) -> bool {
    existing == entry
        || (entry.get("env").is_none()
            && matching_profile_audience(existing, expected_client).is_some()
            && profile_base_entry(existing).as_ref() == Some(entry))
}

fn continue_entry_is_current(existing: &Value, entry: &Value, expected_client: &str) -> bool {
    existing == &continue_entry(entry)
        || (entry.get("env").is_none() && continue_matches(existing, entry, expected_client))
}

/// Whether a saved profile audience is canonical for the client that owns
/// this config file: no audience, or exactly that client. Any other
/// environment is not canonical. `setup` and `doctor` share this rule.
pub(crate) fn registration_audience_is_canonical(entry: &Value, expected_client: &str) -> bool {
    match registration_profile_client(entry) {
        Ok(None) => true,
        Ok(Some(client)) => client == expected_client,
        Err(()) => false,
    }
}

/// The saved `MMCG_PROFILE_CLIENT` when it is exactly the client that owns
/// this config file.
fn matching_profile_audience<'a>(entry: &'a Value, expected_client: &str) -> Option<&'a str> {
    registration_profile_client(entry)
        .ok()
        .flatten()
        .filter(|_| registration_audience_is_canonical(entry, expected_client))
}

/// If the proposed entry has no environment and the saved one names only the
/// profile audience for this config's client, keep that audience. Then
/// `--force` without `--profile-client` does not drop what `init` wrote.
fn keep_saved_profile_audience(existing: Option<&Value>, entry: &mut Value, expected_client: &str) {
    if entry.get("env").is_some() {
        return;
    }
    if existing.is_some_and(|current| matching_profile_audience(current, expected_client).is_some())
    {
        entry["env"] = json!({"MMCG_PROFILE_CLIENT": expected_client});
    }
}

fn keep_saved_continue_audience(
    existing: Option<&Value>,
    entry: &mut Value,
    expected_client: &str,
) {
    keep_saved_profile_audience(
        existing.and_then(|value| value.pointer("/mcpServers/0")),
        entry,
        expected_client,
    );
}

/// When a saved profile audience would not appear in the entry this command
/// writes, tell the user that `--force` without `--profile-client` drops it.
fn audience_drop_note(existing: Option<&Value>, entry: &Value) -> Option<String> {
    let saved = registration_profile_client(existing?).ok().flatten()?;
    let kept = registration_profile_client(entry).ok().flatten();
    if kept == Some(saved) {
        return None;
    }
    Some(format!(
        "The saved MMCG_PROFILE_CLIENT={saved} audience is not in the entry this command would write. Pass --profile-client to keep an audience. --force without that flag drops it."
    ))
}

fn continue_audience_drop_note(existing: Option<&Value>, entry: &Value) -> Option<String> {
    audience_drop_note(
        existing.and_then(|value| value.pointer("/mcpServers/0")),
        entry,
    )
}

/// The environment `setup` may write into an `mmcg` entry: none, or exactly
/// one valid `MMCG_PROFILE_CLIENT`. Returns `Ok(None)` for no `env` or an
/// empty one, `Ok(Some(client))` for a profile audience and `Err(())` for any
/// other environment. `setup`, `doctor` and the workflow audit share this rule.
pub(crate) fn registration_profile_client(entry: &Value) -> Result<Option<&str>, ()> {
    let Some(env) = entry.get("env") else {
        return Ok(None);
    };
    let env = env.as_object().ok_or(())?;
    match env.len() {
        0 => Ok(None),
        1 => env
            .get("MMCG_PROFILE_CLIENT")
            .and_then(Value::as_str)
            .filter(|client| crate::miner::access::valid_client_id(client))
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    }
}

/// Whether a saved entry is one `setup` writes for `canonical`. A profile
/// audience is accepted only when it equals `expected_client`, the client
/// that owns the config file. Claude's CLI also saves `type = "stdio"` and an
/// empty `env`, which mean the same as leaving them out. Any other command,
/// argument, environment, transport or unknown field is a customized entry.
pub(crate) fn registration_matches(
    observed: &Value,
    canonical: &Value,
    expected_client: &str,
) -> bool {
    if !registration_audience_is_canonical(observed, expected_client) {
        return false;
    }
    let mut observed = observed.clone();
    let Some(fields) = observed.as_object_mut() else {
        return false;
    };
    if fields.get("type").and_then(Value::as_str) == Some("stdio") {
        fields.remove("type");
    }
    fields.remove("env");
    observed == *canonical
}

/// MCP config file location on disk + a short label for diff headers.
#[derive(Debug, Clone)]
pub struct Target {
    pub path: PathBuf,
    pub label: String,
}

impl Target {
    /// Project-local `.mcp.json` at the given root.
    pub fn project(root: &Path) -> Self {
        Self {
            path: root.join(".mcp.json"),
            label: format!("{}/.mcp.json", root.display()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Showed diff only (no `--write`).
    DryRun,
    /// Wrote the MCP config.
    Wrote,
    /// Config already had an mmcg entry equivalent to the proposed one.
    NoChange,
    /// Refused to overwrite a customized mmcg entry without `--force`.
    RefusedOverwrite,
    /// I/O or parse error.
    Error,
}

/// Decide `command` + `args` for the MCP config from how this binary was
/// invoked. Two sources, checked in order:
///
/// 1. `MASTERMIND_INSTALL_MODE` env var set by the npm JS wrapper:
///    - `npx` → one-shot `npx -y @xcraftmind/mastermind`. Pin to
///      `npx -y @xcraftmind/mastermind@<version> serve` so the MCP client
///      launches the same version every time.
///    - `global` → `npm install -g`. Use the wrapper name `mastermind` (on PATH).
///    - `project` → `npm install -D`. Use the project-local bin path so the
///      version pin is honored.
///    - `unknown` → couldn't classify; treat as `global` (safest default).
/// 2. Without an install mode, the npm compatibility wrapper supplies its Node
///    and launcher paths. Direct native invocations use the running binary.
fn mmcg_entry(mmcg_binary: &Path) -> Result<Value, &'static str> {
    #[cfg(test)]
    if let Some(entry) = TEST_CANONICAL_ENTRY.with(|slot| slot.borrow().clone()) {
        return Ok(entry);
    }
    mmcg_entry_for_platform(mmcg_binary, NpmLauncherPlatform::current())
}

fn current_mmcg_entry() -> Result<Value, &'static str> {
    let binary = std::env::current_exe().map_err(|_| "current_executable_unavailable")?;
    mmcg_entry(&binary)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NpmLauncherPlatform {
    Other,
    Windows,
}

impl NpmLauncherPlatform {
    const fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

fn npm_launcher_entry(platform: NpmLauncherPlatform, command: &str, args: Vec<String>) -> Value {
    match platform {
        NpmLauncherPlatform::Other => json!({
            "command": command,
            "args": args,
        }),
        NpmLauncherPlatform::Windows => {
            // npm executables are command shims on Windows, which cannot be
            // launched directly by every MCP client. Disable cmd AutoRun hooks
            // and use its stable /s /c parsing path for the shim.
            let mut shell_args = vec!["/d".into(), "/s".into(), "/c".into(), command.into()];
            shell_args.extend(args);
            json!({
                "command": "cmd.exe",
                "args": shell_args,
            })
        }
    }
}

/// The `node <launcher> serve` entry setup writes for npm installs.
/// Doctor accepts a registration through the same rule.
pub(crate) fn npm_project_launcher(node: &Path, launcher: &Path) -> bool {
    let plain = |path: &Path| {
        path.is_absolute()
            && path.components().all(|part| {
                !matches!(
                    part,
                    std::path::Component::CurDir | std::path::Component::ParentDir
                )
            })
    };
    let node_name = node
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "node" | "node.exe"));
    plain(node) && plain(launcher) && node_name && launcher.ends_with("bin/mastermind.js")
}

fn mmcg_entry_for_platform(
    mmcg_binary: &Path,
    platform: NpmLauncherPlatform,
) -> Result<Value, &'static str> {
    let install_mode = std::env::var("MASTERMIND_INSTALL_MODE").ok();
    let version = std::env::var("MASTERMIND_VERSION").ok();
    let package = std::env::var("MASTERMIND_PACKAGE")
        .ok()
        .unwrap_or_else(|| "@xcraftmind/mastermind".to_string());

    match install_mode.as_deref() {
        Some("npx") => {
            // Pin the version for reproducibility; unpinned
            // `npx @xcraftmind/mastermind` would silently upgrade and could
            // break the integration on a future release.
            let pinned = match version {
                Some(v) => format!("{package}@{v}"),
                None => package,
            };
            let command = match platform {
                NpmLauncherPlatform::Other => "npx",
                NpmLauncherPlatform::Windows => "npx.cmd",
            };
            Ok(npm_launcher_entry(
                platform,
                command,
                vec!["-y".into(), pinned, "serve".into()],
            ))
        }
        Some("project") => {
            // npm knows its resolved launcher. User-scoped MCP must keep that
            // absolute entry point when another repository becomes the cwd.
            if let Some(launcher) = std::env::var_os("MASTERMIND_LAUNCHER_JS") {
                let node = std::env::var_os("MASTERMIND_NODE").ok_or("node_path_missing")?;
                let launcher = PathBuf::from(launcher);
                let node = PathBuf::from(node);
                if !npm_project_launcher(&node, &launcher) {
                    return Err("npm_launcher_path_invalid");
                }
                return Ok(json!({"command":node,"args":[launcher,"serve"]}));
            }
            // Project-local install. Path relative to the project root (where
            // `.mcp.json` lives), so it survives `cd` into subdirs.
            let bin = match platform {
                NpmLauncherPlatform::Other => "./node_modules/.bin/mastermind",
                NpmLauncherPlatform::Windows => r".\node_modules\.bin\mastermind.cmd",
            };
            Ok(npm_launcher_entry(platform, bin, vec!["serve".into()]))
        }
        Some("global") | Some("unknown") => {
            // npm knows the node and launcher it ran. Writing them keeps the
            // entry pointing at this install instead of whatever `mastermind`
            // is first on PATH, and lets doctor confirm it is Mastermind's.
            if platform == NpmLauncherPlatform::Other {
                if let (Some(launcher), Some(node)) = (
                    std::env::var_os("MASTERMIND_LAUNCHER_JS"),
                    std::env::var_os("MASTERMIND_NODE"),
                ) {
                    let launcher = PathBuf::from(launcher);
                    let node = PathBuf::from(node);
                    if npm_project_launcher(&node, &launcher) {
                        return Ok(json!({"command":node,"args":[launcher,"serve"]}));
                    }
                }
            }
            // Otherwise `mastermind` is on PATH via npm's global bin directory.
            let command = match platform {
                NpmLauncherPlatform::Other => "mastermind",
                NpmLauncherPlatform::Windows => "mastermind.cmd",
            };
            Ok(npm_launcher_entry(platform, command, vec!["serve".into()]))
        }
        _ => {
            if install_mode.is_none() {
                let launcher = std::env::var_os("MASTERMIND_LAUNCHER_JS");
                let node = std::env::var_os("MASTERMIND_NODE");
                if launcher.is_some() || node.is_some() {
                    let launcher = PathBuf::from(launcher.ok_or("npm_launcher_path_invalid")?);
                    let node = PathBuf::from(node.ok_or("node_path_missing")?);
                    if !npm_project_launcher(&node, &launcher) {
                        return Err("npm_launcher_path_invalid");
                    }
                    return Ok(json!({"command":node,"args":[launcher,"serve"]}));
                }
            }
            let command = mmcg_binary.to_str().ok_or("mmcg_binary_path_not_utf8")?;
            Ok(json!({
                "command": command,
                "args": ["serve"],
            }))
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_CANONICAL_ENTRY: std::cell::RefCell<Option<Value>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(test)]
struct TestCanonicalEntryGuard {
    previous: Option<Value>,
}

#[cfg(test)]
impl TestCanonicalEntryGuard {
    fn new(entry: Value) -> Self {
        let previous = TEST_CANONICAL_ENTRY.with(|slot| slot.replace(Some(entry)));
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for TestCanonicalEntryGuard {
    fn drop(&mut self) {
        TEST_CANONICAL_ENTRY.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

pub(crate) fn canonical_entry(mmcg_binary: &Path) -> Result<Value, &'static str> {
    mmcg_entry(mmcg_binary)
}

/// Inspect only the saved user registration. Never execute native clients,
/// configured servers, credential helpers or commands embedded in settings.
pub fn inspect_profile_registration(
    client: Client,
    root: &Path,
    mmcg_binary: &Path,
    profile_client: &str,
) -> Result<Value, String> {
    if !matches!(client, Client::Claude | Client::Codex) {
        return Err("profile_registration_client_unsupported".into());
    }
    if !crate::miner::access::valid_client_id(profile_client) {
        return Err("invalid_profile_client".into());
    }
    let root = root
        .canonicalize()
        .map_err(|_| "project_root_unavailable")?;
    if !root.is_dir() {
        return Err("project_root_not_directory".into());
    }
    let inspected = (|| -> Result<(&str, &str), String> {
        let home = setup_home_dir().ok_or("home_directory_unavailable")?;
        let variable = match client {
            Client::Claude => "CLAUDE_CONFIG_DIR",
            _ => "CODEX_HOME",
        };
        let config_dir = std::env::var_os(variable).map(PathBuf::from);
        // Existing synthetic-home tests must never follow the host's overrides.
        #[cfg(test)]
        let config_dir = if TEST_HOME_DIR.with(|slot| slot.borrow().is_some()) {
            None
        } else {
            config_dir
        };
        let path = user_registration_path(client, &home, config_dir.as_deref())?;
        let Some(bytes) = read_config_capped(&path)? else {
            return Ok(("missing_or_stale", "registration_not_found"));
        };
        let value = if client == Client::Claude {
            parse_json_unique(&bytes)?
        } else {
            let text = std::str::from_utf8(&bytes).map_err(|_| "invalid_toml_encoding")?;
            let value: toml::Value = toml::from_str(text).map_err(|_| "invalid_toml")?;
            serde_json::to_value(value).map_err(|_| "invalid_toml_shape")?
        };
        let key = if client == Client::Claude {
            "mcpServers"
        } else {
            "mcp_servers"
        };
        let object = value.as_object().ok_or("invalid_config_root")?;
        let Some(servers) = object.get(key) else {
            return Ok(("missing_or_stale", "registration_not_found"));
        };
        let servers = servers.as_object().ok_or("invalid_mcp_servers")?;
        let Some(entry) = servers.get("mmcg") else {
            return Ok(("missing_or_stale", "registration_not_found"));
        };
        let mut observed = entry.clone();
        if let Some(fields) = observed.as_object_mut() {
            let defaults: &[(&str, Value)] = if client == Client::Claude {
                &[("type", json!("stdio"))]
            } else {
                &[("enabled", json!(true)), ("env_vars", json!([]))]
            };
            for (key, default) in defaults {
                if fields.get(*key) == Some(default) {
                    fields.remove(*key);
                }
            }
            if fields.get("env") == Some(&json!({})) {
                fields.remove("env");
            }
        }
        let mut expected = mmcg_entry(mmcg_binary)?;
        if observed == expected {
            return Ok(("missing_or_stale", "explicit_profile_client_missing"));
        }
        expected["env"] = json!({"MMCG_PROFILE_CLIENT": profile_client});
        if observed == expected {
            Ok(("configured", "user_registration_matches"))
        } else {
            Ok(("customized", "registration_differs"))
        }
    })();
    let (status, reason) = match inspected {
        Ok((status, reason)) => (status, reason.to_string()),
        Err(reason) => ("unavailable", reason),
    };
    Ok(
        json!({"status":status,"reason":reason,"client":client,"profile_client":profile_client,
        "project_root":root,"scope":"user_configuration_only","inspection":"read_only",
        "project_overlays":"not_verified","activation":"not_verified","runtime_connection":"not_observed"}),
    )
}

pub(crate) fn user_registration_path(
    client: Client,
    home: &Path,
    config_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if !home.is_absolute() || config_dir.is_some_and(|path| !path.is_absolute()) {
        return Err("config_directory_must_be_absolute".into());
    }
    match client {
        Client::Claude => {
            // Claude keeps its older .config.json when one already exists;
            // otherwise CLAUDE_CONFIG_DIR relocates the global .claude.json.
            let legacy = config_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.join(".claude"))
                .join(".config.json");
            match std::fs::symlink_metadata(&legacy) {
                Ok(_) => return Ok(legacy),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("config_read_failed".into()),
            }
            Ok(config_dir.unwrap_or(home).join(".claude.json"))
        }
        Client::Codex => Ok(config_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(".codex"))
            .join("config.toml")),
        _ => Err("profile_registration_client_unsupported".into()),
    }
}

pub(crate) fn read_json_mmcg(path: &Path) -> Result<Option<Value>, String> {
    read_json_server(path, "mcpServers")
}

/// The `mmcg` entry under `container` in a JSON MCP config. Most clients
/// use `mcpServers`, VS Code uses `servers`.
pub(crate) fn read_json_server(path: &Path, container: &str) -> Result<Option<Value>, String> {
    let Some(bytes) = read_capped(path)? else {
        return Ok(None);
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    let value = parse_json_unique(&bytes)?;
    if !value.is_object() {
        return Err("invalid_json_root".into());
    }
    let servers = match value.get(container) {
        Some(servers) if !servers.is_object() => return Err("invalid_mcp_servers".into()),
        Some(servers) => servers,
        None => return Ok(None),
    };
    Ok(servers.get("mmcg").cloned())
}

/// Deep-merge `mmcg` into `existing.mcpServers`, preserving other servers.
fn merge_mmcg_entry(existing: &Value, mmcg_entry: &Value) -> Result<Value, String> {
    let mut proposed = existing.clone();
    if !proposed.is_object() {
        return Err("JSON root must be an object".into());
    }
    let obj = proposed.as_object_mut().unwrap();
    let servers = obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| json!({}));
    if !servers.is_object() {
        return Err("`mcpServers` is present but not a JSON object".into());
    }
    let servers_obj = servers.as_object_mut().unwrap();
    servers_obj.insert("mmcg".to_string(), mmcg_entry.clone());
    Ok(proposed)
}

/// Remove the `mmcg` entry from an MCP config file. Leaves other servers intact
/// and leaves an empty `mcpServers` object rather than deleting the file. Safe
/// by default — prints a diff and exits unless `write`.
pub fn remove_claude(target: &Target, write: bool) -> Outcome {
    let request = Request {
        client: Client::Claude,
        scope: Scope::Project,
        root: target
            .path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        config: None,
        write,
        remove: true,
        force: write,
    };
    match current_mmcg_entry() {
        Ok(entry) => run_json(&request, target, &entry),
        Err(class) => finish_error(&request, &target.label, "remove", &json!({}), class),
    }
}

/// Remove mmcg from Claude Code's user scope via `claude mcp remove`. Safe by
/// default: prints the command, exits unless `write`.
pub fn remove_claude_user(write: bool) -> Outcome {
    let request = Request {
        client: Client::Claude,
        scope: Scope::User,
        root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        config: None,
        write,
        remove: true,
        force: write,
    };
    match current_mmcg_entry() {
        Ok(entry) => run_native(&request, &entry),
        Err(class) => finish_error(&request, "native", "remove", &json!({}), class),
    }
}

fn validate_request(request: &Request) -> Result<(), &'static str> {
    match request.client {
        Client::Generic if request.config.is_none() => Err("generic_requires_config"),
        Client::Generic => Ok(()),
        _ if request.config.is_some() => Err("config_only_supported_for_generic"),
        Client::Codex if request.scope == Scope::Project => Err("codex_project_unsupported"),
        _ => Ok(()),
    }
}

fn setup_home_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = TEST_HOME_DIR.with(|slot| slot.borrow().clone()) {
        return Some(home);
    }
    std::env::home_dir()
}

fn target_for(request: &Request) -> Result<Target, &'static str> {
    let home = || setup_home_dir().ok_or("home_directory_unavailable");
    let path = match (request.client, request.scope) {
        (Client::Claude, Scope::Project) => request.root.join(".mcp.json"),
        (Client::Cursor, Scope::Project) => request.root.join(".cursor/mcp.json"),
        (Client::Cursor, Scope::User) => home()?.join(".cursor/mcp.json"),
        (Client::Continue, Scope::Project) => {
            request.root.join(".continue/mcpServers/mastermind.yaml")
        }
        (Client::Continue, Scope::User) => home()?.join(".continue/mcpServers/mastermind.yaml"),
        (Client::Generic, _) => request.config.clone().ok_or("generic_requires_config")?,
        _ => return Err("native_target_has_no_config_path"),
    };
    Ok(Target {
        label: path.display().to_string(),
        path,
    })
}

fn run_json(request: &Request, target: &Target, entry: &Value) -> Outcome {
    let observed = match read_config_snapshot(&target.path) {
        Ok(value) => value,
        Err(class) => {
            return finish_error(request, &target.label, operation(request), entry, &class)
        }
    };
    let observed_bytes = observed.as_ref().map(ConfigSnapshot::bytes);
    let mut config = match observed_bytes {
        None => json!({}),
        Some([]) => json!({}),
        Some(bytes) => match parse_json_unique(bytes) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                return finish_error(
                    request,
                    &target.label,
                    operation(request),
                    entry,
                    "invalid_json_root",
                )
            }
            Err(class) => {
                return finish_error(request, &target.label, operation(request), entry, &class)
            }
        },
    };
    let existing = match config.get("mcpServers") {
        Some(servers) if !servers.is_object() => {
            return finish_error(
                request,
                &target.label,
                operation(request),
                entry,
                "invalid_mcp_servers",
            )
        }
        Some(servers) => servers.get("mmcg").cloned(),
        None => None,
    };
    let expected_client = client_label(request.client);
    let mut entry = entry.clone();
    if !request.remove {
        keep_saved_profile_audience(existing.as_ref(), &mut entry, expected_client);
    }
    let entry = &entry;

    if request.remove {
        let Some(ref current) = existing else {
            return finish_outcome(request, &target.label, "remove", entry, Outcome::NoChange);
        };
        let customized = !json_entry_is_current(current, entry, expected_client);
        if customized && !request.force {
            return finish_setup_outcome(
                request,
                &target.label,
                "remove",
                entry,
                Outcome::RefusedOverwrite,
                existing.as_ref(),
            );
        }
        if !request.write {
            return finish_setup_outcome(
                request,
                &target.label,
                "remove",
                entry,
                Outcome::DryRun,
                existing.as_ref(),
            );
        }
        if customized {
            if let Some(bytes) = observed_bytes {
                if backup_private(&target.path, bytes).is_err() {
                    return finish_error(request, &target.label, "remove", entry, "backup_failed");
                }
            }
        }
        if let Some(servers) = config.get_mut("mcpServers").and_then(Value::as_object_mut) {
            servers.remove("mmcg");
        }
    } else {
        if existing
            .as_ref()
            .is_some_and(|current| json_entry_is_current(current, entry, expected_client))
        {
            return finish_outcome(request, &target.label, "install", entry, Outcome::NoChange);
        }
        let profile_upgrade = existing
            .as_ref()
            .is_some_and(|current| profile_base_entry(entry).as_ref() == Some(current));
        let customized = existing.is_some() && !profile_upgrade;
        if customized && !request.force {
            return finish_setup_outcome(
                request,
                &target.label,
                "install",
                entry,
                Outcome::RefusedOverwrite,
                existing.as_ref(),
            );
        }
        if !request.write {
            return finish_setup_outcome(
                request,
                &target.label,
                "install",
                entry,
                Outcome::DryRun,
                existing.as_ref(),
            );
        }
        if customized {
            if let Some(bytes) = observed_bytes {
                if backup_private(&target.path, bytes).is_err() {
                    return finish_error(request, &target.label, "install", entry, "backup_failed");
                }
            }
        }
        config = match merge_mmcg_entry(&config, entry) {
            Ok(value) => value,
            Err(class) => return finish_error(request, &target.label, "install", entry, &class),
        };
    }

    let mut body = match serde_json::to_vec_pretty(&config) {
        Ok(body) => body,
        Err(_) => {
            return finish_error(
                request,
                &target.label,
                operation(request),
                entry,
                "serialization_failed",
            )
        }
    };
    body.push(b'\n');
    match safe_replace(&target.path, observed.as_ref(), &body) {
        Ok(()) => finish_setup_outcome(
            request,
            &target.label,
            operation(request),
            entry,
            Outcome::Wrote,
            existing.as_ref(),
        ),
        Err(class) => finish_error(request, &target.label, operation(request), entry, &class),
    }
}

/// [`registration_matches`] for a Continue file, which holds the entry under
/// `mcpServers[0]` with its own name and schema fields. The audience is
/// accepted only when it equals `expected_client`.
pub(crate) fn continue_matches(observed: &Value, canonical: &Value, expected_client: &str) -> bool {
    let Some(server) = observed.pointer("/mcpServers/0") else {
        return false;
    };
    if !registration_audience_is_canonical(server, expected_client) {
        return false;
    }
    match registration_profile_client(server) {
        Ok(None) => *observed == continue_entry(canonical),
        Ok(Some(client)) => {
            let mut expected = canonical.clone();
            expected["env"] = json!({"MMCG_PROFILE_CLIENT": client});
            *observed == continue_entry(&expected)
        }
        Err(()) => false,
    }
}

pub(crate) fn continue_entry(entry: &Value) -> Value {
    let mut result = json!({
        "name": "Mastermind MCP",
        "version": "1.0.0",
        "schema": "v1",
        "mcpServers": [{
            "name": "mmcg",
            "command": entry.get("command").cloned().unwrap_or(Value::Null),
            "args": entry.get("args").cloned().unwrap_or_else(|| json!([])),
        }],
    });
    if let Some(env) = entry.get("env") {
        result["mcpServers"][0]["env"] = env.clone();
    }
    result
}

fn run_continue(request: &Request, target: &Target, entry: &Value) -> Outcome {
    let observed = match read_config_snapshot(&target.path) {
        Ok(value) => value,
        Err(class) => {
            return finish_error(request, &target.label, operation(request), entry, &class)
        }
    };
    let observed_bytes = observed.as_ref().map(ConfigSnapshot::bytes);
    let existing = match observed_bytes {
        None => None,
        Some(bytes) => match std::str::from_utf8(bytes)
            .map_err(|_| "invalid_yaml_encoding".to_string())
            .and_then(|body| {
                serde_norway::from_str::<Value>(body).map_err(|_| "invalid_yaml".to_string())
            }) {
            Ok(value) => Some(value),
            Err(class) => {
                return finish_error(request, &target.label, operation(request), entry, &class)
            }
        },
    };

    let expected_client = client_label(request.client);
    let mut entry = entry.clone();
    if !request.remove {
        keep_saved_continue_audience(existing.as_ref(), &mut entry, expected_client);
    }
    let entry = &entry;
    let canonical = continue_entry(entry);

    if request.remove {
        let Some(current) = existing.as_ref() else {
            return finish_outcome(request, &target.label, "remove", entry, Outcome::NoChange);
        };
        let customized = !continue_entry_is_current(current, entry, expected_client);
        if customized && !request.force {
            return finish_setup_outcome(
                request,
                &target.label,
                "remove",
                entry,
                Outcome::RefusedOverwrite,
                existing.as_ref(),
            );
        }
        if !request.write {
            return finish_setup_outcome(
                request,
                &target.label,
                "remove",
                entry,
                Outcome::DryRun,
                existing.as_ref(),
            );
        }
        if customized {
            if let Some(bytes) = observed_bytes {
                if backup_private(&target.path, bytes).is_err() {
                    return finish_error(request, &target.label, "remove", entry, "backup_failed");
                }
            }
        }
        return match safe_remove(&target.path, observed.as_ref()) {
            Ok(()) => finish_outcome(request, &target.label, "remove", entry, Outcome::Wrote),
            Err(class) => finish_error(request, &target.label, "remove", entry, &class),
        };
    }

    if existing
        .as_ref()
        .is_some_and(|current| continue_entry_is_current(current, entry, expected_client))
    {
        return finish_outcome(request, &target.label, "install", entry, Outcome::NoChange);
    }
    let profile_upgrade = existing.as_ref().is_some_and(|current| {
        profile_base_entry(entry)
            .map(|base| continue_entry(&base))
            .as_ref()
            == Some(current)
    });
    if existing.is_some() && !profile_upgrade && !request.force {
        return finish_setup_outcome(
            request,
            &target.label,
            "install",
            entry,
            Outcome::RefusedOverwrite,
            existing.as_ref(),
        );
    }
    if !request.write {
        return finish_setup_outcome(
            request,
            &target.label,
            "install",
            entry,
            Outcome::DryRun,
            existing.as_ref(),
        );
    }
    if existing.is_some() && !profile_upgrade {
        if let Some(bytes) = observed_bytes {
            if backup_private(&target.path, bytes).is_err() {
                return finish_error(request, &target.label, "install", entry, "backup_failed");
            }
        }
    }
    let body = match serde_norway::to_string(&canonical) {
        Ok(body) => body,
        Err(_) => {
            return finish_error(
                request,
                &target.label,
                "install",
                entry,
                "serialization_failed",
            )
        }
    };
    match safe_replace(&target.path, observed.as_ref(), body.as_bytes()) {
        Ok(()) => finish_setup_outcome(
            request,
            &target.label,
            "install",
            entry,
            Outcome::Wrote,
            existing.as_ref(),
        ),
        Err(class) => finish_error(request, &target.label, "install", entry, &class),
    }
}

#[derive(Debug)]
struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    #[cfg(all(test, unix))]
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedNativeState {
    Claude {
        command_fields: Vec<String>,
        args_fields: Vec<String>,
        profile: NativeProfileSettings,
    },
    Codex {
        enabled: bool,
        command: String,
        args: Vec<String>,
        profile: NativeProfileSettings,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NativeProfileSettings {
    environment: Value,
    customized: Value,
}

impl NativeProfileSettings {
    fn matches(&self, environment: &Value) -> bool {
        self.environment == *environment && self.customized == json!({})
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeState {
    Absent,
    Canonical(ParsedNativeState),
    ProfileUpgrade(ParsedNativeState),
    Customized(ParsedNativeState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExecutableIdentity {
    canonical_path: PathBuf,
    size: u64,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    mtime_seconds: i64,
    #[cfg(unix)]
    mtime_nanoseconds: i64,
    #[cfg(not(unix))]
    readonly: bool,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl ExecutableIdentity {
    fn capture(path: &Path) -> Result<Self, String> {
        let canonical_path = path
            .canonicalize()
            .map_err(|_| "native_executable_identity_failed".to_string())?;
        let metadata = std::fs::metadata(&canonical_path)
            .map_err(|_| "native_executable_identity_failed".to_string())?;
        if !metadata.is_file() {
            return Err("native_executable_identity_failed".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(Self {
                canonical_path,
                size: metadata.len(),
                device: metadata.dev(),
                inode: metadata.ino(),
                mode: metadata.mode(),
                uid: metadata.uid(),
                mtime_seconds: metadata.mtime(),
                mtime_nanoseconds: metadata.mtime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                canonical_path,
                size: metadata.len(),
                readonly: metadata.permissions().readonly(),
                modified: metadata.modified().ok(),
            })
        }
    }

    fn verify(&self, path: &Path) -> Result<(), String> {
        match Self::capture(path) {
            Ok(current) if current == *self => Ok(()),
            _ => Err("native_executable_changed".into()),
        }
    }
}

fn run_native(request: &Request, entry: &Value) -> Outcome {
    let name = match request.client {
        Client::Claude => "claude",
        Client::Codex => "codex",
        _ => {
            return finish_error(
                request,
                "native",
                operation(request),
                entry,
                "invalid_native_client",
            )
        }
    };
    let program = match resolve_native_cli(name, &request.root) {
        Ok(program) => program,
        Err(class) => return finish_error(request, "native", operation(request), entry, &class),
    };
    let identity = match ExecutableIdentity::capture(&program) {
        Ok(identity) => identity,
        Err(class) => return finish_error(request, "native", operation(request), entry, &class),
    };
    let inspected = match native_inspect(request.client, &program, &identity, entry) {
        Ok(state) => state,
        Err(class) => return finish_error(request, "native", operation(request), entry, &class),
    };
    let saved = native_saved_entry(&inspected);
    let mut entry = entry.clone();
    if !request.remove {
        keep_saved_profile_audience(saved.as_ref(), &mut entry, client_label(request.client));
    }
    let entry = &entry;
    let present = !matches!(inspected, NativeState::Absent);
    let canonical = matches!(inspected, NativeState::Canonical(_));
    let profile_upgrade = matches!(inspected, NativeState::ProfileUpgrade(_));

    if request.remove {
        if !present {
            return finish_setup_outcome(
                request,
                "native",
                "remove",
                entry,
                Outcome::NoChange,
                saved.as_ref(),
            );
        }
        if !canonical && !request.force {
            return finish_setup_outcome(
                request,
                "native",
                "remove",
                entry,
                Outcome::RefusedOverwrite,
                saved.as_ref(),
            );
        }
    } else if canonical {
        return finish_setup_outcome(
            request,
            "native",
            "install",
            entry,
            Outcome::NoChange,
            saved.as_ref(),
        );
    } else if present && !profile_upgrade && !request.force {
        return finish_setup_outcome(
            request,
            "native",
            "install",
            entry,
            Outcome::RefusedOverwrite,
            saved.as_ref(),
        );
    }

    if !request.write {
        return finish_setup_outcome(
            request,
            "native",
            operation(request),
            entry,
            Outcome::DryRun,
            saved.as_ref(),
        );
    }
    let rechecked = match native_inspect(request.client, &program, &identity, entry) {
        Ok(state) => state,
        Err(class) => return finish_error(request, "native", operation(request), entry, &class),
    };
    if inspected != rechecked {
        return finish_error(
            request,
            "native",
            operation(request),
            entry,
            "native_state_changed",
        );
    }

    // Codex replaces by name. Removing first leaves project tool rules without a transport.
    let remove_first = present && (request.remove || request.client == Client::Claude);
    if remove_first {
        let remove_args = native_remove_args(request.client);
        match run_native_checked(request.client, &program, &identity, &remove_args) {
            Ok(output) if output.status.success() => {}
            _ => {
                return finish_error(
                    request,
                    "native",
                    operation(request),
                    entry,
                    "native_remove_failed",
                )
            }
        }
    }
    if request.remove {
        return match native_inspect(request.client, &program, &identity, entry) {
            Ok(NativeState::Absent) => finish_setup_outcome(
                request,
                "native",
                "remove",
                entry,
                Outcome::Wrote,
                saved.as_ref(),
            ),
            Ok(_) => finish_error(
                request,
                "native",
                "remove",
                entry,
                "native_remove_not_confirmed",
            ),
            Err(class) => finish_error(request, "native", "remove", entry, &class),
        };
    }
    let add_args = native_add_args(request.client, entry);
    match run_native_checked(request.client, &program, &identity, &add_args) {
        Ok(output) if output.status.success() => {
            match native_inspect(request.client, &program, &identity, entry) {
                Ok(NativeState::Canonical(_)) => finish_setup_outcome(
                    request,
                    "native",
                    "install",
                    entry,
                    Outcome::Wrote,
                    saved.as_ref(),
                ),
                Ok(_) => finish_error(
                    request,
                    "native",
                    "install",
                    entry,
                    "native_install_not_confirmed",
                ),
                Err(class) => finish_error(request, "native", "install", entry, &class),
            }
        }
        _ => {
            let class = if remove_first {
                restore_claude_after_failed_add(&program, &identity, entry, &inspected)
            } else {
                "native_add_failed"
            };
            finish_error(request, "native", "install", entry, class)
        }
    }
}

fn run_native_checked(
    client: Client,
    program: &Path,
    identity: &ExecutableIdentity,
    args: &[String],
) -> Result<BoundedOutput, String> {
    identity.verify(program)?;
    if client == Client::Codex {
        // A project overlay can prevent even `mcp list` from loading a missing user entry.
        if std::env::var_os("CODEX_HOME").is_some_and(|path| Path::new(&path).is_relative()) {
            return Err("config_directory_must_be_absolute".into());
        }
        let home = setup_home_dir().ok_or("home_directory_unavailable")?;
        return run_bounded_at(program, args, Some(&home), PROCESS_TIMEOUT);
    }
    run_bounded(program, args)
}

fn native_inspect(
    client: Client,
    program: &Path,
    identity: &ExecutableIdentity,
    entry: &Value,
) -> Result<NativeState, String> {
    let args = match client {
        Client::Claude => vec!["mcp".into(), "get".into(), "mmcg".into()],
        // `codex mcp get` uses a nonzero exit status both when the named entry
        // is absent and when configuration loading fails. Listing JSON keeps
        // absence as a successful, structurally checkable empty result.
        Client::Codex => vec!["mcp".into(), "list".into(), "--json".into()],
        _ => return Err("invalid_native_client".into()),
    };
    let output = run_native_checked(client, program, identity, &args)?;
    match client {
        Client::Codex => codex_list_matches(&output, entry),
        Client::Claude => native_matches(client, &output, entry),
        _ => unreachable!(),
    }
}

fn native_matches(
    client: Client,
    output: &BoundedOutput,
    entry: &Value,
) -> Result<NativeState, String> {
    if output.stdout_truncated || output.stderr_truncated {
        return Err("native_output_truncated".into());
    }
    if !output.status.success() {
        return Ok(NativeState::Absent);
    }
    let command = entry
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "native_entry_invalid".to_string())?;
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .ok_or_else(|| "native_entry_invalid".to_string())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "native_entry_invalid".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;

    let parsed = match client {
        Client::Claude => parse_claude_native(&output.stdout)?,
        Client::Codex => parse_codex_native(&output.stdout)?,
        _ => return Err("invalid_native_client".into()),
    };
    classify_native_state(
        parsed,
        command,
        &args,
        entry.get("env"),
        client_label(client),
    )
}

fn codex_list_matches(output: &BoundedOutput, entry: &Value) -> Result<NativeState, String> {
    if output.stdout_truncated || output.stderr_truncated {
        return Err("native_output_truncated".into());
    }
    if !output.status.success() {
        return Err("native_inspect_failed".into());
    }
    let command = entry
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "native_entry_invalid".to_string())?;
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .ok_or_else(|| "native_entry_invalid".to_string())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "native_entry_invalid".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let value = parse_json_unique(&output.stdout).map_err(|_| "native_parse_failed".to_string())?;
    let mut servers = value
        .as_array()
        .ok_or_else(|| "native_parse_failed".to_string())?
        .iter()
        .filter(|server| server.get("name").and_then(Value::as_str) == Some("mmcg"));
    let Some(server) = servers.next() else {
        return Ok(NativeState::Absent);
    };
    if servers.next().is_some() {
        return Err("native_parse_failed".into());
    }
    classify_native_state(
        parse_codex_native_value(server)?,
        command,
        &args,
        entry.get("env"),
        client_label(Client::Codex),
    )
}

fn classify_native_state(
    parsed: ParsedNativeState,
    command: &str,
    args: &[String],
    environment: Option<&Value>,
    expected_client: &str,
) -> Result<NativeState, String> {
    let (canonical_command, profile) = match &parsed {
        ParsedNativeState::Claude {
            command_fields,
            args_fields,
            profile,
        } => (
            command_fields.as_slice() == [command] && args_fields.as_slice() == [args.join(" ")],
            profile,
        ),
        ParsedNativeState::Codex {
            enabled,
            command: observed_command,
            args: observed_args,
            profile,
        } => (
            *enabled && observed_command == command && observed_args.as_slice() == args,
            profile,
        ),
    };
    if !canonical_command {
        return Ok(NativeState::Customized(parsed));
    }
    if let Some(expected) = environment {
        if profile.matches(expected) {
            Ok(NativeState::Canonical(parsed))
        } else if profile.matches(&json!({})) {
            Ok(NativeState::ProfileUpgrade(parsed))
        } else {
            Ok(NativeState::Customized(parsed))
        }
    } else if native_saved_is_canonical_without_proposed_env(profile, expected_client) {
        Ok(NativeState::Canonical(parsed))
    } else {
        Ok(NativeState::Customized(parsed))
    }
}

fn native_profile_entry(profile: &NativeProfileSettings) -> Value {
    let mut entry = json!({});
    if profile
        .environment
        .as_object()
        .is_some_and(|environment| !environment.is_empty())
    {
        entry["env"] = profile.environment.clone();
    }
    entry
}

fn native_saved_is_canonical_without_proposed_env(
    profile: &NativeProfileSettings,
    expected_client: &str,
) -> bool {
    profile.customized == json!({})
        && (profile.environment == json!({})
            || matching_profile_audience(&native_profile_entry(profile), expected_client).is_some())
}

fn native_saved_entry(state: &NativeState) -> Option<Value> {
    let profile = match state {
        NativeState::Absent => return None,
        NativeState::Canonical(parsed)
        | NativeState::ProfileUpgrade(parsed)
        | NativeState::Customized(parsed) => parsed,
    };
    let profile = match profile {
        ParsedNativeState::Claude { profile, .. } | ParsedNativeState::Codex { profile, .. } => {
            profile
        }
    };
    Some(native_profile_entry(profile))
}

fn parse_claude_native(bytes: &[u8]) -> Result<ParsedNativeState, String> {
    let body = std::str::from_utf8(bytes).map_err(|_| "native_parse_failed".to_string())?;
    let mut command_fields = Vec::new();
    let mut args_fields = Vec::new();
    let mut environment = serde_json::Map::new();
    let mut customized = serde_json::Map::new();
    let mut in_environment = false;
    let mut environment_seen = false;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if in_environment && raw_line.starts_with("    ") && !line.is_empty() {
            match raw_line[4..].split_once('=') {
                Some((key, value)) if !key.is_empty() => {
                    if environment.insert(key.into(), json!(value)).is_some() {
                        customized.insert("duplicate_environment".into(), json!(true));
                    }
                }
                _ => {
                    customized.insert("unparsed_environment".into(), json!(true));
                }
            }
            continue;
        }
        if in_environment && !line.is_empty() {
            customized.insert("unparsed_environment".into(), json!(true));
        }
        in_environment = false;
        if let Some(value) = line.strip_prefix("Command:") {
            command_fields.push(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Args:") {
            args_fields.push(value.trim().to_string());
        } else if line == "Environment:" {
            if environment_seen {
                customized.insert("duplicate_environment".into(), json!(true));
            }
            environment_seen = true;
            in_environment = true;
        } else if let Some(value) = line.strip_prefix("Environment:") {
            customized.insert("unparsed_environment".into(), json!(value));
        } else if let Some(value) = line.strip_prefix("Timeout:") {
            customized.insert("timeout".into(), json!(value));
        } else if let Some(value) = line.strip_prefix("Type:") {
            if value.trim() != "stdio" {
                customized.insert("type".into(), json!(value));
            }
        } else if let Some(value) = line.strip_prefix("Scope:") {
            if !value.trim().starts_with("User config") {
                customized.insert("scope".into(), json!(value));
            }
        }
    }
    Ok(ParsedNativeState::Claude {
        command_fields,
        args_fields,
        profile: NativeProfileSettings {
            environment: Value::Object(environment),
            customized: Value::Object(customized),
        },
    })
}

fn parse_codex_native(bytes: &[u8]) -> Result<ParsedNativeState, String> {
    let value = parse_json_unique(bytes).map_err(|_| "native_parse_failed".to_string())?;
    parse_codex_native_value(&value)
}

fn parse_codex_native_value(value: &Value) -> Result<ParsedNativeState, String> {
    let server = value
        .as_object()
        .ok_or_else(|| "native_parse_failed".to_string())?;
    if server.get("name").and_then(Value::as_str) != Some("mmcg") {
        return Err("native_parse_failed".into());
    }
    let enabled = server
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| "native_parse_failed".to_string())?;
    let transport = server
        .get("transport")
        .and_then(Value::as_object)
        .ok_or_else(|| "native_parse_failed".to_string())?;
    if transport.get("type").and_then(Value::as_str) != Some("stdio") {
        return Err("native_parse_failed".into());
    }
    let command = transport
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "native_parse_failed".to_string())?
        .to_string();
    let args = transport
        .get("args")
        .and_then(Value::as_array)
        .ok_or_else(|| "native_parse_failed".to_string())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "native_parse_failed".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let environment = transport
        .get("env")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut customized_transport = transport.clone();
    for field in ["type", "command", "args", "env"] {
        customized_transport.remove(field);
    }
    for field in ["env_vars", "cwd"] {
        if customized_transport
            .get(field)
            .is_some_and(|value| value.is_null() || (field == "env_vars" && value == &json!([])))
        {
            customized_transport.remove(field);
        }
    }
    let mut customized = server.clone();
    for field in ["name", "enabled", "transport", "auth_status"] {
        customized.remove(field);
    }
    for field in ["disabled_reason", "startup_timeout_sec", "tool_timeout_sec"] {
        if customized.get(field).is_some_and(Value::is_null) {
            customized.remove(field);
        }
    }
    if !customized_transport.is_empty() {
        customized.insert("transport".into(), Value::Object(customized_transport));
    }
    Ok(ParsedNativeState::Codex {
        enabled,
        command,
        args,
        profile: NativeProfileSettings {
            environment,
            customized: Value::Object(customized),
        },
    })
}

fn restore_claude_after_failed_add(
    program: &Path,
    identity: &ExecutableIdentity,
    entry: &Value,
    prior: &NativeState,
) -> &'static str {
    let client = Client::Claude;
    let restored = restorable_claude_entry(prior).is_some_and(|restore| {
        run_native_checked(
            client,
            program,
            identity,
            &native_add_args(client, &restore),
        )
        .is_ok_and(|output| output.status.success())
            && native_inspect(client, program, identity, entry).is_ok_and(|state| state == *prior)
    });
    if restored {
        "native_add_failed_restored"
    } else {
        "native_add_failed_not_restored"
    }
}

fn restorable_claude_entry(state: &NativeState) -> Option<Value> {
    let (NativeState::Canonical(parsed)
    | NativeState::ProfileUpgrade(parsed)
    | NativeState::Customized(parsed)) = state
    else {
        return None;
    };
    let ParsedNativeState::Claude {
        command_fields,
        args_fields,
        profile,
    } = parsed
    else {
        return None;
    };
    let ([command], [args]) = (command_fields.as_slice(), args_fields.as_slice()) else {
        return None;
    };
    // `claude mcp get` joins arguments with spaces, so embedded spaces cannot be recovered.
    let args: Vec<_> = args.split_whitespace().collect();
    (profile.customized == json!({}))
        .then(|| json!({"command": command, "args": args, "env": profile.environment}))
}

fn native_remove_args(client: Client) -> Vec<String> {
    match client {
        Client::Claude => vec![
            "mcp".into(),
            "remove".into(),
            "mmcg".into(),
            "-s".into(),
            "user".into(),
        ],
        Client::Codex => vec!["mcp".into(), "remove".into(), "mmcg".into()],
        _ => Vec::new(),
    }
}

fn native_add_args(client: Client, entry: &Value) -> Vec<String> {
    let mut args = match client {
        Client::Claude => vec![
            "mcp".into(),
            "add".into(),
            "--scope".into(),
            "user".into(),
            "mmcg".into(),
        ],
        Client::Codex => vec!["mcp".into(), "add".into(), "mmcg".into()],
        _ => Vec::new(),
    };
    if let Some(environment) = entry.get("env").and_then(Value::as_object) {
        for (key, value) in environment {
            if let Some(value) = value.as_str() {
                args.extend(["--env".into(), format!("{key}={value}")]);
            }
        }
    }
    args.push("--".into());
    if let Some(command) = entry.get("command").and_then(Value::as_str) {
        args.push(command.into());
    }
    if let Some(entry_args) = entry.get("args").and_then(Value::as_array) {
        args.extend(
            entry_args
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string),
        );
    }
    args
}

pub(crate) fn parse_json_unique(bytes: &[u8]) -> Result<Value, String> {
    crate::strict_json::parse(bytes, crate::strict_json::Floats::Accept)
        .map_err(|_| "invalid_or_duplicate_json".to_string())
}

fn read_capped(path: &Path) -> Result<Option<Vec<u8>>, String> {
    read_config_capped(path)
}

struct ConfigSnapshot {
    root: crate::bounded_fs::RootCapability,
    target: PathBuf,
    bytes: Vec<u8>,
    identity: crate::bounded_fs::StableFileIdentity,
}

impl ConfigSnapshot {
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

fn read_config_snapshot(path: &Path) -> Result<Option<ConfigSnapshot>, String> {
    ensure_safe_target(path)?;
    let (root, target) = match crate::bounded_fs::open_file_target(path) {
        Ok(target) => target,
        Err(crate::bounded_fs::BoundedReadError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(None)
        }
        Err(_) => return Err("config_read_failed".into()),
    };
    match crate::bounded_fs::read_regular_file_with_capability(
        &root,
        &target,
        CONFIG_MAX_BYTES as u64,
        CONFIG_MAX_BYTES as u64,
        crate::bounded_fs::ReadControl::default(),
    ) {
        Ok(file) => Ok(Some(ConfigSnapshot {
            root,
            target,
            bytes: file.bytes,
            identity: file.identity,
        })),
        Err(crate::bounded_fs::BoundedReadError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(crate::bounded_fs::BoundedReadError::NotRegular) => Err("config_not_regular".into()),
        Err(crate::bounded_fs::BoundedReadError::TooLarge { .. }) => Err("config_too_large".into()),
        Err(_) => Err("config_read_failed".into()),
    }
}

pub(crate) fn read_config_capped(path: &Path) -> Result<Option<Vec<u8>>, String> {
    read_config_snapshot(path).map(|snapshot| snapshot.map(|snapshot| snapshot.bytes))
}

fn redact_entry(entry: &Value) -> Value {
    let mut redacted = serde_json::Map::new();
    if let Some(command) = entry.get("command").and_then(Value::as_str) {
        redacted.insert("command".into(), Value::String(command.into()));
    }
    let arg_count = entry
        .get("args")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    redacted.insert("arg_count".into(), json!(arg_count));
    if let Some(fields) = entry.as_object() {
        for key in fields
            .keys()
            .filter(|key| *key != "command" && *key != "args")
        {
            redacted.insert(key.clone(), Value::String("<redacted>".into()));
        }
    }
    Value::Object(redacted)
}

fn map_config_write(result: Result<(), crate::bounded_fs::BoundedReadError>) -> Result<(), String> {
    result.map_err(|error| match error {
        crate::bounded_fs::BoundedReadError::SnapshotChanged => {
            "config_changed_concurrently".to_string()
        }
        crate::bounded_fs::BoundedReadError::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
            ) =>
        {
            "config_changed_concurrently".to_string()
        }
        _ => "atomic_replace_failed".to_string(),
    })
}

fn snapshot_read_error(error: crate::bounded_fs::BoundedReadError) -> String {
    match error {
        crate::bounded_fs::BoundedReadError::TooLarge { .. } => "config_too_large".into(),
        crate::bounded_fs::BoundedReadError::SnapshotChanged
        | crate::bounded_fs::BoundedReadError::NotRegular => "config_changed_concurrently".into(),
        crate::bounded_fs::BoundedReadError::Io(error)
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            "config_changed_concurrently".into()
        }
        _ => "config_recheck_failed".into(),
    }
}

fn recheck_config_snapshot(observed: &ConfigSnapshot) -> Result<(), String> {
    let current = crate::bounded_fs::read_regular_file_expected(
        &observed.root,
        &observed.target,
        CONFIG_MAX_BYTES as u64,
        CONFIG_MAX_BYTES as u64,
        crate::bounded_fs::ReadControl::default(),
        Some(observed.identity),
    )
    .map_err(snapshot_read_error)?;
    if current.bytes.as_slice() != observed.bytes.as_slice() {
        return Err("config_changed_concurrently".into());
    }
    Ok(())
}

fn safe_replace(path: &Path, observed: Option<&ConfigSnapshot>, body: &[u8]) -> Result<(), String> {
    ensure_safe_target(path)?;
    if let Some(observed) = observed {
        recheck_config_snapshot(observed)?;
        #[cfg(unix)]
        let unix_mode = observed.identity.attributes() as u32 & 0o777;
        #[cfg(not(unix))]
        let unix_mode = 0o600;
        return map_config_write(
            crate::bounded_fs::write_atomic_regular_file_expected_with_capability_mode(
                &observed.root,
                &observed.target,
                body,
                unix_mode,
                crate::bounded_fs::AtomicWriteExpectation::File(observed.identity),
            ),
        );
    }

    let (root, target) = crate::bounded_fs::prepare_file_target(path)
        .map_err(|_| "parent_create_failed".to_string())?;
    match crate::bounded_fs::read_regular_file_with_capability(
        &root,
        &target,
        CONFIG_MAX_BYTES as u64,
        CONFIG_MAX_BYTES as u64,
        crate::bounded_fs::ReadControl::default(),
    ) {
        Ok(_) => return Err("config_changed_concurrently".into()),
        Err(crate::bounded_fs::BoundedReadError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(crate::bounded_fs::BoundedReadError::TooLarge { .. }) => {
            return Err("config_too_large".into())
        }
        Err(crate::bounded_fs::BoundedReadError::NotRegular) => {
            return Err("config_changed_concurrently".into())
        }
        Err(_) => return Err("config_recheck_failed".into()),
    }
    let missing = crate::bounded_fs::inspect_absent_path(
        &root,
        &target,
        crate::bounded_fs::ReadControl::default(),
    )
    .map_err(|_| "config_recheck_failed".to_string())?
    .ok_or_else(|| "config_changed_concurrently".to_string())?;
    map_config_write(
        crate::bounded_fs::write_atomic_regular_file_expected_with_capability_mode(
            &root,
            &target,
            body,
            0o600,
            crate::bounded_fs::AtomicWriteExpectation::Missing(missing),
        ),
    )
}

fn safe_remove(path: &Path, observed: Option<&ConfigSnapshot>) -> Result<(), String> {
    ensure_safe_target(path)?;
    let observed = observed.ok_or_else(|| "config_changed_concurrently".to_string())?;
    recheck_config_snapshot(observed)?;
    crate::bounded_fs::remove_regular_file_expected_with_capability(
        &observed.root,
        &observed.target,
        observed.identity,
    )
    .map_err(|error| match error {
        crate::bounded_fs::BoundedReadError::SnapshotChanged
        | crate::bounded_fs::BoundedReadError::NotRegular => {
            "config_changed_concurrently".to_string()
        }
        crate::bounded_fs::BoundedReadError::Io(error)
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            "config_changed_concurrently".to_string()
        }
        _ => "config_remove_failed".to_string(),
    })
}

fn backup_private(path: &Path, body: &[u8]) -> Result<PathBuf, String> {
    let home = setup_home_dir().ok_or_else(|| "home_directory_unavailable".to_string())?;
    let directory = home.join(".mastermind/setup-backups");
    let (root, _) = crate::bounded_fs::prepare_file_target(&directory.join(".backup-anchor"))
        .map_err(|_| "backup_directory_failed".to_string())?;
    root.set_root_directory_mode(0o700)
        .map_err(|_| "backup_directory_mode_failed".to_string())?;
    static NEXT_BACKUP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let source = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let mut label = String::new();
            let mut separator = false;
            for character in name.chars() {
                if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                    if separator && !label.is_empty() {
                        label.push('-');
                    }
                    label.push(character);
                    separator = false;
                } else {
                    separator = true;
                }
                if label.len() >= 48 {
                    break;
                }
            }
            label
        })
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| "config".into());
    for _ in 0..128 {
        let id = NEXT_BACKUP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let backup = root
            .requested_root()
            .join(format!("{source}-{}-{id}.bak", std::process::id()));
        let missing = match crate::bounded_fs::inspect_absent_path(
            &root,
            &backup,
            crate::bounded_fs::ReadControl::default(),
        ) {
            Ok(Some(missing)) => missing,
            Ok(None) => continue,
            Err(_) => return Err("backup_create_failed".into()),
        };
        match crate::bounded_fs::write_atomic_regular_file_expected_with_capability(
            &root,
            &backup,
            body,
            true,
            crate::bounded_fs::AtomicWriteExpectation::Missing(missing),
        ) {
            Ok(()) => return Ok(backup),
            Err(crate::bounded_fs::BoundedReadError::Io(error))
                if error.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                continue
            }
            Err(_) => return Err("backup_write_failed".into()),
        }
    }
    Err("backup_create_failed".into())
}

fn ensure_safe_target(path: &Path) -> Result<(), String> {
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err("parent_traversal_rejected".into());
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|_| "current_directory_unavailable".to_string())?
            .join(path)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component.as_os_str());
        // A Windows verbatim/UNC prefix is not a path that can be inspected
        // until its root and at least one normal component have been joined.
        // Filesystem roots cannot themselves be symlinks on either platform.
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("symlink_target_rejected".into())
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("target_inspection_failed".into()),
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static TEST_NATIVE_BIN: std::cell::RefCell<Option<PathBuf>> = const {
        std::cell::RefCell::new(None)
    };
    static TEST_HOME_DIR: std::cell::RefCell<Option<PathBuf>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(all(test, unix))]
struct TestNativeBinGuard {
    previous: Option<PathBuf>,
}

#[cfg(all(test, unix))]
impl TestNativeBinGuard {
    fn new(directory: PathBuf) -> Self {
        let previous = TEST_NATIVE_BIN.with(|slot| slot.replace(Some(directory)));
        Self { previous }
    }
}

#[cfg(all(test, unix))]
impl Drop for TestNativeBinGuard {
    fn drop(&mut self) {
        TEST_NATIVE_BIN.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

#[cfg(test)]
struct TestHomeDirGuard {
    previous: Option<PathBuf>,
}

#[cfg(test)]
impl TestHomeDirGuard {
    fn new(directory: PathBuf) -> Self {
        let previous = TEST_HOME_DIR.with(|slot| slot.replace(Some(directory)));
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for TestHomeDirGuard {
    fn drop(&mut self) {
        TEST_HOME_DIR.with(|slot| {
            slot.replace(self.previous.take());
        });
    }
}

/// Name every non-absolute `PATH` entry, or `None` when all of them are safe.
///
/// An empty entry is the dangerous case and the common one: POSIX reads it as
/// the current directory, so the resolved binary would depend on where the
/// command was run from.
pub(crate) fn describe_unsafe_path_entries(path: &std::ffi::OsStr) -> Option<String> {
    let mut offenders = Vec::new();
    for (index, entry) in std::env::split_paths(path).enumerate() {
        if entry.is_absolute() {
            continue;
        }
        offenders.push(if entry.as_os_str().is_empty() {
            format!("#{index} is empty, which POSIX reads as the current directory")
        } else {
            format!("#{index} is relative: {}", entry.display())
        });
    }
    if offenders.is_empty() {
        return None;
    }
    Some(format!(
        "PATH entry {}. Mastermind skips it when it looks up `claude`, `codex` or a \
verification command, because a binary found through it depends on the working directory. \
`~` is not expanded inside PATH: write `$HOME/...` in the shell profile. An empty entry is \
usually a stray colon.",
        offenders.join("; ")
    ))
}

fn error_hint(class: &str) -> Option<String> {
    match class {
        "path_unavailable" => Some("PATH is not set in this environment".to_string()),
        "native_inspect_failed" => Some(
            "Codex did not return a usable MCP list. Run `codex mcp list --json` directly, fix its configuration error, then retry."
                .to_string(),
        ),
        "native_install_not_confirmed" => Some(
            "Codex accepted the add command but the requested active entry was not observed. Run `codex mcp list --json` before retrying."
                .to_string(),
        ),
        "native_add_failed_restored" => Some(
            "The new MCP entry could not be added, so setup put the previous mmcg entry back unchanged."
                .to_string(),
        ),
        "native_add_failed_not_restored" => Some(
            "Claude Code could not add the new mmcg entry or restore the previous one. Run `claude mcp get mmcg` to check the saved entry before retrying setup."
                .to_string(),
        ),
        "native_remove_not_confirmed" => Some(
            "Codex accepted the remove command but the entry is still listed. Run `codex mcp list --json` before retrying."
                .to_string(),
        ),
        _ => None,
    }
}

/// Largest native client executable that gets fingerprinted. Claude Code ships
/// as one self-contained binary of several hundred MiB, and it keeps growing.
pub(crate) const NATIVE_CLI_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Stream a resolved native CLI through SHA-256 without holding it in memory.
/// Returns the lowercase hex digest and the file's identity.
pub(crate) fn fingerprint_native_cli(
    path: &Path,
    control: crate::bounded_fs::ReadControl<'_>,
) -> Result<(String, crate::bounded_fs::BoundedFile), crate::bounded_fs::BoundedReadError> {
    use sha2::Digest;
    let parent = crate::bounded_fs::RootCapability::open(
        path.parent()
            .ok_or(crate::bounded_fs::BoundedReadError::InvalidPath)?,
    )?;
    let mut hasher = sha2::Sha256::new();
    let file = crate::bounded_fs::copy_regular_file_with_capability(
        &parent,
        path,
        NATIVE_CLI_MAX_BYTES,
        control,
        None,
        &mut crate::hex::Sha256Writer {
            hasher: &mut hasher,
            inner: std::io::sink(),
        },
    )?;
    Ok((crate::hex::encode(&hasher.finalize()), file))
}

/// Resolve a native CLI through the absolute `PATH` entries and reject any
/// binary whose canonical location is inside the repository it will operate on.
/// Relative and empty entries are skipped: searching them would make the
/// result depend on the working directory.
pub fn resolve_native_cli(name: &str, root: &Path) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|_| "root_resolution_failed".to_string())?;
    #[cfg(test)]
    if let Some(directory) = TEST_NATIVE_BIN.with(|slot| slot.borrow().clone()) {
        return resolve_native_from_directories(name, &root, [directory]);
    }
    let path = std::env::var_os("PATH").ok_or_else(|| "path_unavailable".to_string())?;
    resolve_native_from_directories(name, &root, std::env::split_paths(&path))
}

fn resolve_native_from_directories(
    name: &str,
    root: &Path,
    directories: impl IntoIterator<Item = PathBuf>,
) -> Result<PathBuf, String> {
    for directory in directories {
        if !directory.is_absolute() {
            continue;
        }
        #[cfg(not(windows))]
        let candidate = directory.join(name);
        #[cfg(windows)]
        let candidate = {
            let plain = directory.join(name);
            if plain.exists() {
                plain
            } else {
                directory.join(format!("{name}.exe"))
            }
        };
        if !candidate.is_file() {
            continue;
        }
        let candidate = candidate
            .canonicalize()
            .map_err(|_| "native_resolution_failed".to_string())?;
        if candidate.starts_with(root) {
            return Err("repository_native_rejected".into());
        }
        return Ok(candidate);
    }
    Err("native_cli_not_found".into())
}

fn run_bounded(program: &Path, args: &[String]) -> Result<BoundedOutput, String> {
    run_bounded_with_timeout(program, args, PROCESS_TIMEOUT)
}

/// Bounded local setup/installer output. Raw stderr is deliberately not exposed.
/// Callers must check both truncation flags before parsing or trusting success.
#[derive(Debug)]
pub struct CommandResult {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Run an explicitly selected executable in a fixed project directory. This
/// shares setup's pipe limits, deadline and descendant cleanup, without a shell.
pub fn run_bounded_command(
    program: &Path,
    args: &[String],
    root: &Path,
    timeout: Duration,
) -> Result<CommandResult, String> {
    if timeout.is_zero() || timeout > Duration::from_secs(60) {
        return Err("command_timeout_invalid".into());
    }
    if !program.is_absolute() {
        return Err("command_program_must_be_absolute".into());
    }
    let root = root
        .canonicalize()
        .map_err(|_| "command_root_unavailable".to_string())?;
    if !root.is_dir() {
        return Err("command_root_not_directory".into());
    }
    let output = run_bounded_at(program, args, Some(&root), timeout)?;
    Ok(CommandResult {
        success: output.status.success(),
        stdout: output.stdout,
        stdout_truncated: output.stdout_truncated,
        stderr_truncated: output.stderr_truncated,
    })
}

fn run_bounded_with_timeout(
    program: &Path,
    args: &[String],
    timeout: Duration,
) -> Result<BoundedOutput, String> {
    run_bounded_at(program, args, None, timeout)
}

fn run_bounded_at(
    program: &Path,
    args: &[String],
    root: Option<&Path>,
    timeout: Duration,
) -> Result<BoundedOutput, String> {
    let mut command = Command::new(program);
    if let Some(root) = root {
        command.current_dir(root);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        // Own descendants as well as the direct CLI process. Some native
        // clients spawn a helper that inherits stdout/stderr and outlives a
        // normally exited parent.
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|_| "native_spawn_failed".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "native_pipe_failed".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "native_pipe_failed".to_string())?;
    let (stdout_sender, stdout_receiver) = std::sync::mpsc::sync_channel(1);
    let (stderr_sender, stderr_receiver) = std::sync::mpsc::sync_channel(1);
    let stdout_reader = std::thread::spawn(move || {
        let _ = stdout_sender.send(drain_bounded(stdout));
    });
    let stderr_reader = std::thread::spawn(move || {
        let _ = stderr_sender.send(drain_bounded(stderr));
    });
    let started = Instant::now();
    let mut status = None;
    let mut exited_at = None;
    let mut stdout_result = None;
    let mut stderr_result = None;
    loop {
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(completed)) => {
                    status = Some(completed);
                    exited_at = Some(Instant::now());
                }
                Ok(None) => {}
                Err(_) => {
                    terminate_process_tree(&mut child);
                    return Err("native_wait_failed".into());
                }
            }
        }
        if stdout_result.is_none() {
            stdout_result = channel_result(&stdout_receiver);
        }
        if stderr_result.is_none() {
            stderr_result = channel_result(&stderr_receiver);
        }
        match (status.take(), stdout_result.take(), stderr_result.take()) {
            (Some(status), Some(stdout), Some(stderr)) => {
                stdout_reader
                    .join()
                    .map_err(|_| "native_reader_failed".to_string())?;
                stderr_reader
                    .join()
                    .map_err(|_| "native_reader_failed".to_string())?;
                let (stdout, stdout_truncated) = stdout?;
                let (stderr, stderr_truncated) = stderr?;
                #[cfg(not(all(test, unix)))]
                let _ = stderr;
                return Ok(BoundedOutput {
                    status,
                    stdout,
                    #[cfg(all(test, unix))]
                    stderr,
                    stdout_truncated,
                    stderr_truncated,
                });
            }
            (pending_status, pending_stdout, pending_stderr) => {
                status = pending_status;
                stdout_result = pending_stdout;
                stderr_result = pending_stderr;
            }
        }
        if status.is_some()
            && exited_at.is_some_and(|exited| exited.elapsed() >= PROCESS_PIPE_DRAIN_GRACE)
            && (stdout_result.is_none() || stderr_result.is_none())
        {
            // The direct process has already completed successfully, so the
            // remaining open pipe belongs to a descendant. Give it a short
            // chance to flush, then terminate only this command's process
            // group and collect its final pipe closure.
            terminate_process_tree(&mut child);
            if stdout_result.is_none() {
                stdout_result = stdout_receiver
                    .recv_timeout(PROCESS_PIPE_CLEANUP_GRACE)
                    .ok();
            }
            if stderr_result.is_none() {
                stderr_result = stderr_receiver
                    .recv_timeout(PROCESS_PIPE_CLEANUP_GRACE)
                    .ok();
            }
            if stdout_result.is_none() || stderr_result.is_none() {
                return Err("native_reader_failed".into());
            }
        }
        if started.elapsed() >= timeout {
            terminate_process_tree(&mut child);
            if stdout_result.is_none() {
                stdout_result = stdout_receiver
                    .recv_timeout(Duration::from_millis(100))
                    .ok();
            }
            if stderr_result.is_none() {
                stderr_result = stderr_receiver
                    .recv_timeout(Duration::from_millis(100))
                    .ok();
            }
            if stdout_result.is_some() {
                let _ = stdout_reader.join();
            }
            if stderr_result.is_some() {
                let _ = stderr_reader.join();
            }
            return Err("native_timeout".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn terminate_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let process_group = child.id() as libc::pid_t;
        // SAFETY: the child starts its own process group before exec. A
        // negative PID targets only that group; failure means it has already
        // exited and is harmless for cleanup.
        unsafe {
            let _ = libc::kill(-process_group, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn channel_result(
    receiver: &std::sync::mpsc::Receiver<Result<(Vec<u8>, bool), String>>,
) -> Option<Result<(Vec<u8>, bool), String>> {
    match receiver.try_recv() {
        Ok(result) => Some(result),
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            Some(Err("native_reader_failed".into()))
        }
    }
}

fn drain_bounded<R: Read>(mut reader: R) -> Result<(Vec<u8>, bool), String> {
    let mut retained = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|_| "native_read_failed".to_string())?;
        if read == 0 {
            break;
        }
        let remaining = PROCESS_OUTPUT_MAX_BYTES.saturating_sub(retained.len());
        let keep = remaining.min(read);
        retained.extend_from_slice(&buffer[..keep]);
        truncated |= keep < read;
    }
    Ok((retained, truncated))
}

fn render_plan_summary(
    request: &Request,
    target: &str,
    action: &str,
    entry: &Value,
    outcome: Outcome,
) -> String {
    format!(
        "client={} scope={} target={} action={} outcome={} command={}",
        client_label(request.client),
        scope_label(request.scope),
        target,
        action,
        outcome_label(outcome),
        serde_json::to_string(&redact_entry(entry)).unwrap_or_else(|_| "{}".into())
    )
}

fn print_plan_summary(
    request: &Request,
    target: &str,
    action: &str,
    entry: &Value,
    outcome: Outcome,
) {
    println!(
        "{}",
        render_plan_summary(request, target, action, entry, outcome)
    );
}

fn finish_outcome(
    request: &Request,
    target: &str,
    action: &str,
    entry: &Value,
    outcome: Outcome,
) -> Outcome {
    finish_setup_outcome(request, target, action, entry, outcome, None)
}

fn finish_setup_outcome(
    request: &Request,
    target: &str,
    action: &str,
    entry: &Value,
    outcome: Outcome,
    existing: Option<&Value>,
) -> Outcome {
    print_plan_summary(request, target, action, entry, outcome);
    if outcome == Outcome::RefusedOverwrite {
        eprintln!("setup error: existing_entry_differs");
        eprintln!("  {}", refused_overwrite_hint(request, existing, entry));
    } else if matches!(outcome, Outcome::DryRun | Outcome::Wrote) {
        if let Some(note) = audience_note_for(request.client, existing, entry) {
            eprintln!("  {note}");
        }
    }
    outcome
}

fn audience_note_for(client: Client, existing: Option<&Value>, entry: &Value) -> Option<String> {
    if client == Client::Continue {
        continue_audience_drop_note(existing, entry)
    } else {
        audience_drop_note(existing, entry)
    }
}

/// Why setup left a saved entry alone and the command that replaces it.
fn refused_overwrite_hint(request: &Request, existing: Option<&Value>, entry: &Value) -> String {
    let mut command = format!(
        "mastermind setup {} --scope {}",
        client_label(request.client),
        scope_label(request.scope)
    );
    if request.remove {
        command.push_str(" --remove");
    }
    let mut hint = format!(
        "The saved mmcg entry is not one this mastermind writes: its command, arguments, environment or settings differ, for example a launcher pinned to an older version. Setup does not replace it without --force. Run `{command}` to see the entry it would write, then `{command} --write --force` to replace it."
    );
    if let Some(note) = audience_note_for(request.client, existing, entry) {
        hint.push(' ');
        hint.push_str(&note);
    }
    hint
}

fn finish_error(
    request: &Request,
    target: &str,
    action: &str,
    entry: &Value,
    class: &str,
) -> Outcome {
    print_plan_summary(request, target, action, entry, Outcome::Error);
    eprintln!("setup error: {class}");
    if let Some(hint) = error_hint(class) {
        eprintln!("  {hint}");
    }
    Outcome::Error
}

fn operation(request: &Request) -> &'static str {
    if request.remove {
        "remove"
    } else {
        "install"
    }
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::DryRun => "dry_run",
        Outcome::Wrote => "wrote",
        Outcome::NoChange => "no_change",
        Outcome::RefusedOverwrite => "refused",
        Outcome::Error => "error",
    }
}

fn client_label(client: Client) -> &'static str {
    match client {
        Client::Claude => "claude",
        Client::Cursor => "cursor",
        Client::Codex => "codex",
        Client::Continue => "continue",
        Client::Generic => "generic",
    }
}

fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::Project => "project",
        Scope::User => "user",
    }
}

#[cfg(test)]
mod path_entry_tests {
    use super::{describe_unsafe_path_entries, resolve_native_from_directories};
    use std::ffi::OsString;
    use std::path::PathBuf;

    // `split_paths` and `is_absolute` are both platform-defined, so the fixtures
    // have to be too: `;` and a drive letter on Windows, `:` and a leading slash
    // elsewhere. Hard-coding POSIX syntax passes locally and fails the matrix.
    #[cfg(not(windows))]
    const SEP: &str = ":";
    #[cfg(windows)]
    const SEP: &str = ";";

    #[cfg(not(windows))]
    const ABS_A: &str = "/usr/bin";
    #[cfg(windows)]
    const ABS_A: &str = r"C:\Windows";

    #[cfg(not(windows))]
    const ABS_B: &str = "/bin";
    #[cfg(windows)]
    const ABS_B: &str = r"C:\Windows\System32";

    #[cfg(not(windows))]
    const REL: &str = "node_modules/.bin";
    #[cfg(windows)]
    const REL: &str = r"node_modules\.bin";

    fn describe(entries: &[&str]) -> Option<String> {
        describe_unsafe_path_entries(&OsString::from(entries.join(SEP)))
    }

    #[test]
    fn native_resolution_rejects_repository_binaries_and_skips_relative_entries() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("repo");
        let inside = root.join("bin");
        let outside = sandbox.path().join("outside-bin");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(inside.join("claude"), b"fixture").unwrap();
        std::fs::write(outside.join("claude"), b"fixture").unwrap();
        let root = root.canonicalize().unwrap();

        assert_eq!(
            resolve_native_from_directories("claude", &root, [inside]).unwrap_err(),
            "repository_native_rejected"
        );
        // A `~/...` entry from a shell profile is relative. Lookup skips it and
        // goes on to the absolute entries instead of failing.
        assert_eq!(
            resolve_native_from_directories(
                "claude",
                &root,
                [
                    PathBuf::from("~").join(".dotnet"),
                    PathBuf::new(),
                    outside.clone()
                ]
            )
            .unwrap(),
            outside.join("claude").canonicalize().unwrap()
        );
    }

    #[test]
    fn native_cli_fingerprint_streams_the_whole_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let path = sandbox.path().join("claude");
        let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let (digest, file) = super::fingerprint_native_cli(
            &path.canonicalize().unwrap(),
            crate::bounded_fs::ReadControl::default(),
        )
        .unwrap();
        assert_eq!(digest, crate::hex::sha256(&bytes));
        assert_eq!(file.declared_len, bytes.len() as u64);
        assert!(file.bytes.is_empty(), "the executable must not be buffered");
    }

    #[test]
    fn absolute_entries_are_safe() {
        assert!(describe(&[ABS_A, ABS_B]).is_none());
    }

    #[test]
    fn an_empty_entry_is_named_as_the_current_directory() {
        let detail = describe(&[ABS_A, "", ABS_B]).expect("empty entry must be reported");
        assert!(detail.contains("#1"), "{detail}");
        assert!(detail.contains("current directory"), "{detail}");

        // A trailing separator is the same defect and the most common spelling of it.
        let trailing = describe(&[ABS_A, ""]).expect("trailing separator must be reported");
        assert!(trailing.contains("current directory"), "{trailing}");
    }

    #[test]
    fn a_relative_entry_is_named_with_its_value() {
        let detail = describe(&[ABS_A, REL]).expect("relative entry must be reported");
        assert!(detail.contains("#1"), "{detail}");
        assert!(detail.contains(REL), "{detail}");
        assert!(!detail.contains("current directory"), "{detail}");
    }

    #[test]
    fn every_offender_is_listed_not_just_the_first() {
        let detail = describe(&[ABS_A, REL, "", ABS_B]).expect("multiple offenders");
        assert!(detail.contains("#1"), "{detail}");
        assert!(detail.contains("#2"), "{detail}");
    }

    #[test]
    fn an_unset_path_reads_as_a_single_current_directory_entry() {
        // `split_paths("")` yields one empty entry rather than none, so an unset
        // PATH is the current-directory case and not a separate one.
        let detail = describe(&[""]).expect("an empty PATH must still be reported");
        assert!(detail.contains("#0"), "{detail}");
        assert!(detail.contains("current directory"), "{detail}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Install the Claude project entry at `target` through the same path the
    /// CLI uses, writing only when `write` is set.
    fn run_claude(target: &Target, mmcg_binary: &Path, write: bool, force: bool) -> Outcome {
        let request = Request {
            client: Client::Claude,
            scope: Scope::Project,
            root: target.path.parent().unwrap_or(Path::new(".")).to_path_buf(),
            config: None,
            write,
            remove: false,
            force,
        };
        match mmcg_entry(mmcg_binary) {
            Ok(entry) => run_json(&request, target, &entry),
            Err(class) => finish_error(&request, &target.label, "install", &json!({}), class),
        }
    }

    // `mmcg_entry` reads process-global MASTERMIND_* env vars. Cargo runs tests
    // in parallel in one process, so an env mutation in one test can leak into
    // another. Every test that sets OR depends on the default of these vars holds
    // this lock for its duration, making them mutually exclusive. Poison-tolerant
    // — one panicking test must not cascade-fail the rest.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "mmcg-setup-{}-{name}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p.canonicalize().unwrap()
    }

    #[cfg(unix)]
    fn successful_status() -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(0)
    }

    #[cfg(windows)]
    fn successful_status() -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(0)
    }

    fn bounded_stdout(stdout: &[u8], truncated: bool) -> BoundedOutput {
        BoundedOutput {
            status: successful_status(),
            stdout: stdout.to_vec(),
            #[cfg(unix)]
            stderr: Vec::new(),
            stdout_truncated: truncated,
            stderr_truncated: false,
        }
    }

    #[test]
    fn merge_preserves_other_servers() {
        let _env = env_lock();
        let existing = json!({
            "mcpServers": {
                "other-server": {"command": "other", "args": ["run"]}
            }
        });
        let entry = mmcg_entry(Path::new("/usr/local/bin/mmcg")).unwrap();
        let merged = merge_mmcg_entry(&existing, &entry).unwrap();
        let servers = merged
            .get("mcpServers")
            .and_then(|s| s.as_object())
            .unwrap();
        assert!(
            servers.contains_key("other-server"),
            "other server should be preserved"
        );
        assert!(servers.contains_key("mmcg"));
        assert_eq!(
            servers.get("mmcg").and_then(|m| m.get("command")),
            Some(&json!("/usr/local/bin/mmcg"))
        );
    }

    #[test]
    fn merge_creates_mcp_servers_object_when_absent() {
        let existing = json!({});
        let entry = mmcg_entry(Path::new("/usr/bin/mmcg")).unwrap();
        let merged = merge_mmcg_entry(&existing, &entry).unwrap();
        assert!(merged.get("mcpServers").is_some());
    }

    #[test]
    fn merge_rejects_non_object_mcp_servers() {
        let existing = json!({"mcpServers": "bogus-string"});
        let entry = mmcg_entry(Path::new("/usr/bin/mmcg")).unwrap();
        assert!(merge_mmcg_entry(&existing, &entry).is_err());
    }

    #[test]
    fn run_claude_dry_run_does_not_write_file() {
        let dir = tmp("dry_run_no_write");
        let target = Target {
            path: dir.join(".mcp.json"),
            label: "<test>".into(),
        };
        let outcome = run_claude(&target, Path::new("/usr/local/bin/mmcg"), false, false);
        assert_eq!(outcome, Outcome::DryRun);
        assert!(!target.path.exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_claude_write_creates_file_with_merged_entry() {
        let _env = env_lock();
        let dir = tmp("write_creates");
        let target = Target {
            path: dir.join(".mcp.json"),
            label: "<test>".into(),
        };
        let outcome = run_claude(&target, Path::new("/usr/local/bin/mmcg"), true, false);
        assert_eq!(outcome, Outcome::Wrote);
        let body = fs::read_to_string(&target.path).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert!(v.pointer("/mcpServers/mmcg/command").is_some());
        assert_eq!(
            v.pointer("/mcpServers/mmcg/command").unwrap(),
            &json!("/usr/local/bin/mmcg")
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_claude_no_change_when_entry_matches() {
        let _env = env_lock();
        let dir = tmp("no_change_match");
        let target = Target {
            path: dir.join(".mcp.json"),
            label: "<test>".into(),
        };
        // Seed the exact entry mmcg_entry would produce.
        fs::write(
            &target.path,
            r#"{
  "mcpServers": {
    "mmcg": {
      "command": "/usr/local/bin/mmcg",
      "args": [
        "serve"
      ]
    }
  }
}"#,
        )
        .unwrap();
        let outcome = run_claude(&target, Path::new("/usr/local/bin/mmcg"), true, false);
        assert_eq!(outcome, Outcome::NoChange);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_claude_refuses_overwrite_without_force() {
        let dir = tmp("refuse_overwrite");
        let target = Target {
            path: dir.join(".mcp.json"),
            label: "<test>".into(),
        };
        // Pre-existing customized entry.
        fs::write(
            &target.path,
            r#"{"mcpServers":{"mmcg":{"command":"/opt/custom/mmcg","args":["serve","--verbose"]}}}"#,
        )
        .unwrap();
        let outcome = run_claude(&target, Path::new("/usr/local/bin/mmcg"), true, false);
        assert_eq!(outcome, Outcome::RefusedOverwrite);
        // Original entry intact.
        let body = fs::read_to_string(&target.path).unwrap();
        assert!(body.contains("/opt/custom/mmcg"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_claude_force_overwrites_customized_entry() {
        let dir = tmp("force_overwrites");
        let _home = TestHomeDirGuard::new(dir.clone());
        let target = Target {
            path: dir.join(".mcp.json"),
            label: "<test>".into(),
        };
        fs::write(
            &target.path,
            r#"{"mcpServers":{"mmcg":{"command":"/opt/custom/mmcg","args":["serve","--verbose"]}}}"#,
        )
        .unwrap();
        let outcome = run_claude(&target, Path::new("/usr/local/bin/mmcg"), true, true);
        assert_eq!(outcome, Outcome::Wrote);
        let body = fs::read_to_string(&target.path).unwrap();
        assert!(body.contains("/usr/local/bin/mmcg"));
        assert!(!body.contains("--verbose"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mmcg_entry_cargo_mode_uses_absolute_binary_path() {
        // No MASTERMIND_INSTALL_MODE → cargo-install / direct-invocation. Must
        // use the absolute binary path so the MCP client launches the exact
        // binary the user just configured. Clear the vars to avoid cross-test
        // contamination.
        let _guard = EnvGuard::clear(&[
            "MASTERMIND_INSTALL_MODE",
            "MASTERMIND_VERSION",
            "MASTERMIND_PACKAGE",
            "MASTERMIND_LAUNCHER_JS",
            "MASTERMIND_NODE",
        ]);
        let entry = mmcg_entry(Path::new("/opt/cargo/bin/mmcg")).unwrap();
        assert_eq!(
            entry.get("command").and_then(|v| v.as_str()),
            Some("/opt/cargo/bin/mmcg")
        );
        assert_eq!(entry.get("args"), Some(&serde_json::json!(["serve"])));
    }

    #[test]
    fn compatibility_setup_uses_the_npm_launcher_without_an_install_mode() {
        let _guard = EnvGuard::clear(&[
            "MASTERMIND_INSTALL_MODE",
            "MASTERMIND_LAUNCHER_JS",
            "MASTERMIND_NODE",
        ]);
        let root = if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        };
        let launcher =
            Path::new(root).join("node_modules/@xcraftmind/mastermind/bin/mastermind.js");
        let node = Path::new(root).join("bin/node");
        std::env::set_var("MASTERMIND_LAUNCHER_JS", &launcher);
        std::env::set_var("MASTERMIND_NODE", &node);

        for platform in [NpmLauncherPlatform::Other, NpmLauncherPlatform::Windows] {
            let entry = mmcg_entry_for_platform(Path::new("/cached/mmcg"), platform).unwrap();
            assert_eq!(entry, json!({"command":node,"args":[launcher,"serve"]}));
            assert!(crate::workflow_audit::valid_mmcg_registration_entry(&entry));
        }
        assert!(std::env::var_os("MASTERMIND_INSTALL_MODE").is_none());
    }

    #[test]
    fn compatibility_setup_rejects_incomplete_or_invalid_launcher_hints() {
        let _guard = EnvGuard::clear(&[
            "MASTERMIND_INSTALL_MODE",
            "MASTERMIND_LAUNCHER_JS",
            "MASTERMIND_NODE",
        ]);
        let root = if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        };
        let launcher = Path::new(root).join("bin/mastermind.js");
        let node = Path::new(root).join("bin/node");
        std::env::set_var("MASTERMIND_LAUNCHER_JS", &launcher);
        assert_eq!(
            mmcg_entry(Path::new("/cached/mmcg")),
            Err("node_path_missing")
        );
        std::env::set_var("MASTERMIND_NODE", &node);
        std::env::remove_var("MASTERMIND_LAUNCHER_JS");
        assert_eq!(
            mmcg_entry(Path::new("/cached/mmcg")),
            Err("npm_launcher_path_invalid")
        );
        std::env::set_var(
            "MASTERMIND_LAUNCHER_JS",
            Path::new(root).join("bin/other.js"),
        );
        assert_eq!(
            mmcg_entry(Path::new("/cached/mmcg")),
            Err("npm_launcher_path_invalid")
        );
        std::env::set_var("MASTERMIND_LAUNCHER_JS", &launcher);
        std::env::set_var("MASTERMIND_NODE", Path::new(root).join("bin/sh"));
        assert_eq!(
            mmcg_entry(Path::new("/cached/mmcg")),
            Err("npm_launcher_path_invalid")
        );
    }

    #[cfg(unix)]
    #[test]
    fn direct_setup_rejects_a_non_utf8_binary_path_before_writing() {
        use std::os::unix::ffi::OsStringExt;

        let _guard = EnvGuard::clear(&[
            "MASTERMIND_INSTALL_MODE",
            "MASTERMIND_VERSION",
            "MASTERMIND_PACKAGE",
            "MASTERMIND_LAUNCHER_JS",
            "MASTERMIND_NODE",
        ]);
        let root = tmp("non_utf8_binary");
        let binary = PathBuf::from(std::ffi::OsString::from_vec(
            b"/tmp/mastermind-\xff".to_vec(),
        ));
        assert_eq!(
            mmcg_entry(&binary).unwrap_err(),
            "mmcg_binary_path_not_utf8"
        );
        let request = Request {
            client: Client::Claude,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: false,
            force: false,
        };
        assert_eq!(
            run_with_profile_client(&request, &binary, None),
            Outcome::Error
        );
        assert!(!root.join(".mcp.json").exists());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn mmcg_entry_global_mode_uses_mastermind_on_non_windows_path() {
        let _guard = EnvGuard::set(&[
            ("MASTERMIND_INSTALL_MODE", "global"),
            ("MASTERMIND_VERSION", "0.22.0"),
            ("MASTERMIND_PACKAGE", "@xcraftmind/mastermind"),
        ]);
        let entry =
            mmcg_entry_for_platform(Path::new("/ignored/path/mmcg"), NpmLauncherPlatform::Other)
                .unwrap();
        assert_eq!(
            entry.get("command").and_then(|v| v.as_str()),
            Some("mastermind"),
            "global install should write the PATH name, not the npm cache path"
        );
    }

    #[test]
    fn mmcg_entry_project_mode_writes_node_modules_bin() {
        let _guard = EnvGuard::set(&[("MASTERMIND_INSTALL_MODE", "project")]);
        let entry = mmcg_entry(Path::new("/ignored")).unwrap();
        let cmd = entry.get("command").and_then(|v| v.as_str()).unwrap();
        if cfg!(windows) {
            assert_eq!(cmd, "cmd.exe");
            assert_eq!(
                entry.get("args"),
                Some(&json!([
                    "/d",
                    "/s",
                    "/c",
                    r".\node_modules\.bin\mastermind.cmd",
                    "serve",
                ]))
            );
        } else {
            assert_eq!(cmd, "./node_modules/.bin/mastermind");
            assert_eq!(entry.get("args"), Some(&json!(["serve"])));
        }
    }

    #[test]
    fn mmcg_entry_npx_mode_pins_version() {
        let _guard = EnvGuard::set(&[
            ("MASTERMIND_INSTALL_MODE", "npx"),
            ("MASTERMIND_VERSION", "0.22.0"),
            ("MASTERMIND_PACKAGE", "@xcraftmind/mastermind"),
        ]);
        let entry = mmcg_entry(Path::new("/ignored")).unwrap();
        assert_eq!(
            entry.get("command").and_then(|v| v.as_str()),
            Some(if cfg!(windows) { "cmd.exe" } else { "npx" })
        );
        let args = entry.get("args").and_then(|v| v.as_array()).unwrap();
        // Version pinned in the package spec arg.
        assert!(
            args.iter()
                .any(|a| a.as_str() == Some("@xcraftmind/mastermind@0.22.0")),
            "expected version-pinned npx package arg; got {:?}",
            args
        );
    }

    #[test]
    fn mmcg_entry_npx_mode_falls_back_when_version_absent() {
        // No MASTERMIND_VERSION → unpinned npx command (wrapper should warn).
        // Still valid MCP config, just not pinned.
        let _guard = EnvGuard::set(&[("MASTERMIND_INSTALL_MODE", "npx")]);
        std::env::remove_var("MASTERMIND_VERSION");
        let entry = mmcg_entry(Path::new("/ignored")).unwrap();
        let args = entry.get("args").and_then(|v| v.as_array()).unwrap();
        assert!(
            args.iter()
                .any(|a| a.as_str() == Some("@xcraftmind/mastermind")),
            "expected unpinned package arg when MASTERMIND_VERSION absent"
        );
    }

    #[test]
    fn windows_npx_mode_runs_the_cmd_shim_through_cmd_exe() {
        let _guard = EnvGuard::set(&[
            ("MASTERMIND_INSTALL_MODE", "npx"),
            ("MASTERMIND_VERSION", "0.22.0"),
            ("MASTERMIND_PACKAGE", "@xcraftmind/mastermind"),
        ]);

        assert_eq!(
            mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Windows).unwrap(),
            json!({
                "command": "cmd.exe",
                "args": [
                    "/d",
                    "/s",
                    "/c",
                    "npx.cmd",
                    "-y",
                    "@xcraftmind/mastermind@0.22.0",
                    "serve",
                ],
            })
        );
    }

    #[test]
    fn windows_project_mode_runs_the_local_cmd_shim_through_cmd_exe() {
        let _guard = EnvGuard::set(&[("MASTERMIND_INSTALL_MODE", "project")]);

        assert_eq!(
            mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Windows).unwrap(),
            json!({
                "command": "cmd.exe",
                "args": [
                    "/d",
                    "/s",
                    "/c",
                    r".\node_modules\.bin\mastermind.cmd",
                    "serve",
                ],
            })
        );
    }

    #[test]
    fn doctor_accepts_the_project_launcher_entry_setup_writes() {
        let root = if cfg!(windows) {
            r"C:\project"
        } else {
            "/project"
        };
        let launcher =
            Path::new(root).join("node_modules/@xcraftmind/mastermind/bin/mastermind.js");
        let node = Path::new(root).join("bin/node");
        let launcher_text = launcher.to_str().unwrap();
        let node_text = node.to_str().unwrap();
        for platform in [NpmLauncherPlatform::Other, NpmLauncherPlatform::Windows] {
            let _guard = EnvGuard::set(&[
                ("MASTERMIND_INSTALL_MODE", "project"),
                ("MASTERMIND_LAUNCHER_JS", launcher_text),
                ("MASTERMIND_NODE", node_text),
            ]);
            let entry = mmcg_entry_for_platform(Path::new("/ignored"), platform).unwrap();
            assert_eq!(
                entry,
                json!({"command": node_text, "args": [launcher_text, "serve"]})
            );
            assert!(crate::workflow_audit::valid_mmcg_registration_entry(&entry));
        }
        let other_script = Path::new(root).join("bin/other.js");
        let _guard = EnvGuard::set(&[
            ("MASTERMIND_INSTALL_MODE", "project"),
            ("MASTERMIND_LAUNCHER_JS", other_script.to_str().unwrap()),
            ("MASTERMIND_NODE", node_text),
        ]);
        assert_eq!(
            mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Other),
            Err("npm_launcher_path_invalid")
        );
        assert!(!crate::workflow_audit::valid_mmcg_registration_entry(
            &json!({"command": node_text, "args": [other_script, "serve"]})
        ));
        assert!(!crate::workflow_audit::valid_mmcg_registration_entry(
            &json!({"command": "node", "args": [launcher_text, "serve"]})
        ));
        // Reviewer counter-examples: another interpreter, or a path with `..`.
        for (command, script) in [
            ("/bin/sh", launcher_text.to_string()),
            (
                node_text,
                format!("{root}/x/../node_modules/@xcraftmind/mastermind/bin/mastermind.js"),
            ),
        ] {
            assert!(
                !npm_project_launcher(Path::new(command), Path::new(&script)),
                "{command} {script}"
            );
        }
    }

    #[test]
    fn global_npm_installs_write_the_node_and_launcher_npm_ran() {
        // Absolute on this host: a Windows path needs a drive.
        let root = if cfg!(windows) {
            "C:/usr/local"
        } else {
            "/usr/local"
        };
        let launcher = format!("{root}/lib/node_modules/@xcraftmind/mastermind/bin/mastermind.js");
        let node = format!("{root}/bin/node");
        let _guard = EnvGuard::set(&[
            ("MASTERMIND_INSTALL_MODE", "global"),
            ("MASTERMIND_LAUNCHER_JS", launcher.as_str()),
            ("MASTERMIND_NODE", node.as_str()),
        ]);
        assert_eq!(
            mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Other).unwrap(),
            json!({"command": node, "args": [launcher, "serve"]})
        );
    }

    #[test]
    fn windows_global_and_unknown_modes_run_the_cmd_shim_through_cmd_exe() {
        for mode in ["global", "unknown"] {
            let _guard = EnvGuard::set(&[("MASTERMIND_INSTALL_MODE", mode)]);
            assert_eq!(
                mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Windows)
                    .unwrap(),
                json!({
                    "command": "cmd.exe",
                    "args": ["/d", "/s", "/c", "mastermind.cmd", "serve"],
                }),
                "install mode {mode} must launch npm's Windows command shim",
            );
        }
    }

    #[test]
    fn non_windows_npm_launchers_keep_the_existing_direct_forms() {
        {
            let _guard = EnvGuard::set(&[
                ("MASTERMIND_INSTALL_MODE", "npx"),
                ("MASTERMIND_VERSION", "0.22.0"),
                ("MASTERMIND_PACKAGE", "@xcraftmind/mastermind"),
            ]);
            assert_eq!(
                mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Other).unwrap(),
                json!({
                    "command": "npx",
                    "args": ["-y", "@xcraftmind/mastermind@0.22.0", "serve"],
                })
            );
        }
        {
            let _guard = EnvGuard::set(&[("MASTERMIND_INSTALL_MODE", "project")]);
            assert_eq!(
                mmcg_entry_for_platform(Path::new("/ignored"), NpmLauncherPlatform::Other).unwrap(),
                json!({
                    "command": "./node_modules/.bin/mastermind",
                    "args": ["serve"],
                })
            );
        }
    }

    /// RAII helper that sets/unsets env vars for a test scope and restores prior
    /// values on drop. Holds `ENV_LOCK` for its lifetime so env-driven tests are
    /// mutually exclusive even under cargo's parallel runner — reader tests that
    /// depend on the default environment take the same lock via `env_lock()`. No
    /// `--test-threads=1` required.
    struct EnvGuard {
        prior: Vec<(String, Option<String>)>,
        // Held until drop so env mutation + restore happen while no other
        // env-touching test runs. Declared after `prior` so it releases only
        // after the Drop impl has restored the prior values.
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(pairs: &[(&str, &str)]) -> Self {
            let _lock = env_lock();
            let prior = pairs
                .iter()
                .map(|(k, _)| (k.to_string(), std::env::var(k).ok()))
                .collect();
            for (k, v) in pairs {
                std::env::set_var(k, v);
            }
            Self { prior, _lock }
        }
        fn clear(keys: &[&str]) -> Self {
            let _lock = env_lock();
            let prior = keys
                .iter()
                .map(|k| (k.to_string(), std::env::var(k).ok()))
                .collect();
            for k in keys {
                std::env::remove_var(k);
            }
            Self { prior, _lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.prior {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn run_claude_preserves_other_servers_through_write() {
        let dir = tmp("other_servers_through_write");
        let target = Target {
            path: dir.join(".mcp.json"),
            label: "<test>".into(),
        };
        fs::write(
            &target.path,
            r#"{"mcpServers":{"other":{"command":"x","args":[]}}}"#,
        )
        .unwrap();
        let _ = run_claude(&target, Path::new("/bin/mmcg"), true, false);
        let body = fs::read_to_string(&target.path).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        let servers = v.get("mcpServers").and_then(|s| s.as_object()).unwrap();
        assert!(servers.contains_key("other"));
        assert!(servers.contains_key("mmcg"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn client_scope_matrix_rejects_invalid_combinations_before_io() {
        let root = tmp("matrix").join("does-not-exist");
        let invalid = [
            Request {
                client: Client::Codex,
                scope: Scope::Project,
                root: root.clone(),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Generic,
                scope: Scope::User,
                root: root.clone(),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Cursor,
                scope: Scope::Project,
                root: root.clone(),
                config: Some(root.join("config.json")),
                write: true,
                remove: false,
                force: false,
            },
        ];
        for request in invalid {
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::Error
            );
        }
        assert!(!root.exists());
    }

    #[test]
    fn json_setup_preserves_unrelated_servers_and_rejects_duplicate_keys() {
        let root = tmp("json-merge");
        let config = root.join("config.json");
        fs::write(
            &config,
            r#"{"other":{"kept":true},"mcpServers":{"other":{"command":"other"}}}"#,
        )
        .unwrap();
        let request = Request {
            client: Client::Generic,
            scope: Scope::Project,
            root: root.clone(),
            config: Some(config.clone()),
            write: true,
            remove: false,
            force: false,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Wrote
        );
        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(value.pointer("/other/kept"), Some(&json!(true)));
        assert!(value.pointer("/mcpServers/other").is_some());
        assert!(value.pointer("/mcpServers/mmcg").is_some());

        // Client configs carry fractional values such as cost totals.
        fs::write(&config, br#"{"mcpServers":{},"cost":0.25}"#).unwrap();
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Wrote
        );
        let value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(value.pointer("/cost"), Some(&json!(0.25)));

        fs::write(&config, br#"{"mcpServers":{},"nested":{"x":1,"x":2}}"#).unwrap();
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Error
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn setup_keeps_a_profile_audience_written_by_init() {
        let root = tmp("init-audience");
        let path = root.join(".cursor/mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let _entry = TestCanonicalEntryGuard::new(base.clone());
        let mut written = json!({"mcpServers": {"mmcg": base.clone()}});
        written["mcpServers"]["mmcg"]["env"] = json!({"MMCG_PROFILE_CLIENT": "cursor"});
        fs::write(&path, serde_json::to_vec_pretty(&written).unwrap()).unwrap();
        let request = Request {
            client: Client::Cursor,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: false,
            force: false,
        };
        // Cursor project uses JSON. Without --profile-client the proposed
        // entry has no env. The saved init-shaped entry for cursor must stay.
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::NoChange
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            written
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn setup_rejects_a_profile_audience_for_a_different_client() {
        let root = tmp("mismatched-audience");
        let path = root.join(".cursor/mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let _entry = TestCanonicalEntryGuard::new(base.clone());
        let mut written = json!({"mcpServers": {"mmcg": base.clone()}});
        written["mcpServers"]["mmcg"]["env"] = json!({"MMCG_PROFILE_CLIENT": "claude"});
        fs::write(&path, serde_json::to_vec_pretty(&written).unwrap()).unwrap();
        let request = Request {
            client: Client::Cursor,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: false,
            force: false,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::RefusedOverwrite
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            written
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn setup_force_without_profile_client_keeps_a_matching_audience() {
        let root = tmp("keep-matching-audience");
        let path = root.join(".cursor/mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let _entry = TestCanonicalEntryGuard::new(base.clone());
        let mut written = json!({"mcpServers": {"mmcg": base.clone()}});
        written["mcpServers"]["mmcg"]["env"] = json!({"MMCG_PROFILE_CLIENT": "cursor"});
        written["mcpServers"]["mmcg"]["cwd"] = json!("/custom");
        fs::write(&path, serde_json::to_vec_pretty(&written).unwrap()).unwrap();
        let request = Request {
            client: Client::Cursor,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: false,
            force: true,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Wrote
        );
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            saved["mcpServers"]["mmcg"]["env"],
            json!({"MMCG_PROFILE_CLIENT": "cursor"})
        );
        assert!(saved["mcpServers"]["mmcg"].get("cwd").is_none());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn setup_force_without_profile_client_drops_a_mismatched_audience() {
        let root = tmp("drop-mismatched-audience");
        let path = root.join(".cursor/mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let _entry = TestCanonicalEntryGuard::new(base.clone());
        let mut written = json!({"mcpServers": {"mmcg": base.clone()}});
        written["mcpServers"]["mmcg"]["env"] = json!({"MMCG_PROFILE_CLIENT": "claude"});
        fs::write(&path, serde_json::to_vec_pretty(&written).unwrap()).unwrap();
        let request = Request {
            client: Client::Cursor,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: false,
            force: true,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Wrote
        );
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(saved["mcpServers"]["mmcg"].get("env").is_none(), "{saved}");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn refused_overwrite_names_force_and_the_setup_command() {
        let request = Request {
            client: Client::Claude,
            scope: Scope::User,
            root: PathBuf::from("."),
            config: None,
            write: false,
            remove: false,
            force: false,
        };
        let hint = super::refused_overwrite_hint(&request, None, &json!({"command": "/bin/mmcg"}));
        assert!(hint.contains("--force"), "{hint}");
        assert!(
            hint.contains("mastermind setup claude --scope user"),
            "{hint}"
        );
        assert!(
            hint.contains("mastermind setup claude --scope user --write --force"),
            "{hint}"
        );
        let existing = json!({
            "command": "/old/mmcg",
            "args": ["serve"],
            "env": {"MMCG_PROFILE_CLIENT": "claude"},
        });
        let proposed = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let hint = super::refused_overwrite_hint(&request, Some(&existing), &proposed);
        assert!(hint.contains("MMCG_PROFILE_CLIENT=claude"), "{hint}");
        assert!(
            hint.contains("Pass --profile-client to keep an audience"),
            "{hint}"
        );
        assert!(
            hint.contains("--force without that flag drops it"),
            "{hint}"
        );
    }

    #[test]
    fn profile_client_setup_validates_before_io_and_previews_without_writes() {
        let _entry = TestCanonicalEntryGuard::new(json!({
            "command": "/bin/mmcg", "args": ["serve"],
        }));
        let directory = tmp("profile-client-validation");
        let root = directory.join("missing");
        let request = Request {
            client: Client::Generic,
            scope: Scope::Project,
            root: root.clone(),
            config: Some(root.join("config.json")),
            write: true,
            remove: false,
            force: true,
        };
        for invalid in [
            "",
            "../other",
            "client name",
            "codex\nOTHER=value",
            &"a".repeat(65),
        ] {
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), Some(invalid)),
                Outcome::Error
            );
            assert!(!root.exists());
        }
        let preview = Request {
            write: false,
            ..request
        };
        assert_eq!(
            run_with_profile_client(&preview, Path::new("/bin/mmcg"), Some("codex")),
            Outcome::DryRun
        );
        assert!(!root.exists());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn profile_client_migrates_only_the_default_json_entry_and_keeps_other_settings() {
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let _entry = TestCanonicalEntryGuard::new(base.clone());
        let root = tmp("profile-client-json");
        let config = root.join("config.json");
        let original = json!({
            "settings": {"env": {"PRIVATE": "keep-root-setting"}},
            "mcpServers": {
                "other": {"command": "custom", "env": {"TOKEN": "keep-other-env"}},
                "mmcg": base,
            },
        });
        fs::write(&config, serde_json::to_vec(&original).unwrap()).unwrap();
        let mut request = Request {
            client: Client::Generic,
            scope: Scope::Project,
            root: root.clone(),
            config: Some(config.clone()),
            write: false,
            remove: false,
            force: false,
        };
        let before = fs::read(&config).unwrap();
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("codex")),
            Outcome::DryRun
        );
        assert_eq!(fs::read(&config).unwrap(), before);
        request.write = true;
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("codex")),
            Outcome::Wrote
        );
        let migrated: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(migrated["settings"], original["settings"]);
        assert_eq!(
            migrated["mcpServers"]["other"],
            original["mcpServers"]["other"]
        );
        assert_eq!(
            migrated["mcpServers"]["mmcg"]["env"],
            json!({"MMCG_PROFILE_CLIENT": "codex"})
        );
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("codex")),
            Outcome::NoChange
        );
        request.write = false;
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("codex")),
            Outcome::NoChange
        );

        request.write = true;
        for customized in [
            json!({"command": "/bin/mmcg", "args": ["serve"], "env": {}}),
            json!({"command": "/bin/mmcg", "args": ["serve"], "env": {"MMCG_PROFILE_CLIENT": "other"}}),
            json!({"command": "/bin/mmcg", "args": ["serve"], "env": {"TOKEN": "secret"}}),
            json!({"command": "/bin/mmcg", "args": ["serve"], "env": {"MMCG_PROFILE_CLIENT": "codex", "TOKEN": "secret"}}),
            json!({"command": "/custom/mmcg", "args": ["serve"]}),
        ] {
            let mut custom = original.clone();
            custom["mcpServers"]["mmcg"] = customized;
            let bytes = serde_json::to_vec(&custom).unwrap();
            fs::write(&config, &bytes).unwrap();
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("codex")),
                Outcome::RefusedOverwrite
            );
            assert_eq!(fs::read(&config).unwrap(), bytes);
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn profile_client_continue_migration_preserves_custom_file_protection() {
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let _entry = TestCanonicalEntryGuard::new(base.clone());
        let root = tmp("profile-client-continue");
        let target = root.join(".continue/mcpServers/mastermind.yaml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(
            &target,
            serde_norway::to_string(&continue_entry(&base)).unwrap(),
        )
        .unwrap();
        let request = Request {
            client: Client::Continue,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: false,
            force: false,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("continue")),
            Outcome::Wrote
        );
        let mut value: Value = serde_norway::from_slice(&fs::read(&target).unwrap()).unwrap();
        assert_eq!(
            value["mcpServers"][0]["env"],
            json!({"MMCG_PROFILE_CLIENT": "continue"})
        );
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("continue")),
            Outcome::NoChange
        );
        value["mcpServers"][0]["env"]["TOKEN"] = json!("kept-private");
        let customized = serde_norway::to_string(&value).unwrap();
        fs::write(&target, &customized).unwrap();
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), Some("continue")),
            Outcome::RefusedOverwrite
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), customized);
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn profile_registration_status_never_executes_clients_servers_or_helpers() {
        let root = tmp("registration-data-only");
        let binaries = tmp("registration-traps");
        for name in ["claude", "codex", "server"] {
            crate::test_executable::write_executable(
                binaries.join(name),
                "#!/bin/sh\n: > \"$0.executed\"\nexit 1\n",
            );
        }
        let _native = TestNativeBinGuard::new(binaries.clone());
        let entry = json!({"command": binaries.join("server"), "args": ["serve"]});
        let _canonical = TestCanonicalEntryGuard::new(entry.clone());
        let home = root.join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        let _home = TestHomeDirGuard::new(home.clone());
        let mut claude = entry.clone();
        claude["type"] = json!("stdio");
        claude["env"] = json!({"MMCG_PROFILE_CLIENT": "claude"});
        let claude_path = home.join(".claude.json");
        let claude_bytes = serde_json::to_vec(&json!({
            "mcpServers": {"mmcg": claude, "private": {"env": {"TOKEN": "hidden-value"}}},
            "apiKeyHelper": binaries.join("server"),
            "projects": {"ignored-overlay": {"mcpServers": {"mmcg": {"command": "other"}}}},
        }))
        .unwrap();
        fs::write(&claude_path, &claude_bytes).unwrap();
        let codex_path = home.join(".codex/config.toml");
        let codex_text = format!(
            "credential = 'hidden-value'\n[mcp_servers.mmcg]\ncommand = {:?}\nargs = ['serve']\nenabled = true\nenv_vars = []\n[mcp_servers.mmcg.env]\nMMCG_PROFILE_CLIENT = 'codex'\n",
            binaries.join("server").to_str().unwrap()
        );
        fs::write(&codex_path, &codex_text).unwrap();
        for client in [Client::Claude, Client::Codex] {
            let report = inspect_profile_registration(
                client,
                &root,
                Path::new("/unused"),
                client_label(client),
            )
            .unwrap();
            assert_eq!(report["status"], "configured");
            assert_eq!(report["scope"], "user_configuration_only");
            assert_eq!(report["project_overlays"], "not_verified");
            assert_eq!(report["runtime_connection"], "not_observed");
            assert!(!serde_json::to_string(&report)
                .unwrap()
                .contains("hidden-value"));
            let mismatch =
                inspect_profile_registration(client, &root, Path::new("/unused"), "other").unwrap();
            assert_eq!(mismatch["status"], "customized");
        }
        assert_eq!(fs::read(&claude_path).unwrap(), claude_bytes);
        assert_eq!(fs::read_to_string(&codex_path).unwrap(), codex_text);
        assert!(!root.join(".mastermind").exists());
        for name in ["claude", "codex", "server"] {
            assert!(!binaries.join(format!("{name}.executed")).exists());
        }
        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(binaries).ok();
    }

    #[test]
    fn profile_registration_status_preserves_missing_and_rejects_ambiguous_data() {
        let _entry =
            TestCanonicalEntryGuard::new(json!({"command": "/bin/mmcg", "args": ["serve"]}));
        let root = tmp("registration-missing-invalid");
        let home = root.join("missing-home");
        let _home = TestHomeDirGuard::new(home.clone());
        for client in [Client::Claude, Client::Codex] {
            let report =
                inspect_profile_registration(client, &root, Path::new("/unused"), "codex").unwrap();
            assert_eq!(report["status"], "missing_or_stale");
            assert_eq!(report["reason"], "registration_not_found");
        }
        assert!(!home.exists());
        assert_eq!(
            inspect_profile_registration(
                Client::Codex,
                &root.join("absent"),
                Path::new("/unused"),
                "bad client"
            )
            .unwrap_err(),
            "invalid_profile_client"
        );
        fs::create_dir_all(home.join(".codex")).unwrap();
        for (client, path, contents) in [
            (
                Client::Claude,
                home.join(".claude.json"),
                b"{\"mcpServers\":{},\"mcpServers\":{}}".as_slice(),
            ),
            (
                Client::Codex,
                home.join(".codex/config.toml"),
                b"[mcp_servers.mmcg]\ncommand='secret'\ncommand='other'\n".as_slice(),
            ),
        ] {
            fs::write(&path, contents).unwrap();
            let report =
                inspect_profile_registration(client, &root, Path::new("/unused"), "codex").unwrap();
            assert_eq!(report["status"], "unavailable");
            assert!(!report.to_string().contains("secret"));
            assert_eq!(fs::read(path).unwrap(), contents);
        }
        let path = home.join(".claude.json");
        fs::write(&path, b"{\"mcpServers\":{\"mmcg\":{\"type\":\"stdio\",\"command\":\"/bin/mmcg\",\"args\":[\"serve\"],\"env\":{}}}}").unwrap();
        let report =
            inspect_profile_registration(Client::Claude, &root, Path::new("/unused"), "claude")
                .unwrap();
        assert_eq!(report["status"], "missing_or_stale");
        assert_eq!(report["reason"], "explicit_profile_client_missing");
        fs::write(&path, vec![b' '; CONFIG_MAX_BYTES + 1]).unwrap();
        let report =
            inspect_profile_registration(Client::Claude, &root, Path::new("/unused"), "claude")
                .unwrap();
        assert_eq!(report["status"], "unavailable");
        assert_eq!(report["reason"], "config_too_large");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn user_registration_paths_honor_overrides_and_claude_legacy_precedence() {
        let root = tmp("registration-paths");
        let home = root.join("home");
        let override_dir = root.join("override");
        assert_eq!(
            user_registration_path(Client::Claude, &home, None).unwrap(),
            home.join(".claude.json")
        );
        assert_eq!(
            user_registration_path(Client::Codex, &home, None).unwrap(),
            home.join(".codex/config.toml")
        );
        assert_eq!(
            user_registration_path(Client::Claude, &home, Some(&override_dir)).unwrap(),
            override_dir.join(".claude.json")
        );
        assert_eq!(
            user_registration_path(Client::Codex, &home, Some(&override_dir)).unwrap(),
            override_dir.join("config.toml")
        );
        for client in [Client::Claude, Client::Codex] {
            assert!(user_registration_path(client, &home, Some(Path::new("relative"))).is_err());
            assert!(user_registration_path(client, &home, Some(Path::new(""))).is_err());
        }
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(home.join(".claude/.config.json"), b"{}").unwrap();
        assert_eq!(
            user_registration_path(Client::Claude, &home, None).unwrap(),
            home.join(".claude/.config.json")
        );
        fs::create_dir_all(&override_dir).unwrap();
        fs::write(override_dir.join(".config.json"), b"{}").unwrap();
        assert_eq!(
            user_registration_path(Client::Claude, &home, Some(&override_dir)).unwrap(),
            override_dir.join(".config.json")
        );
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn profile_registration_status_rejects_linked_native_configuration() {
        use std::os::unix::fs::symlink;

        let root = tmp("registration-linked");
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let _home = TestHomeDirGuard::new(home.clone());
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("config.toml"), b"[mcp_servers]\n").unwrap();
        fs::write(outside.join("config.json"), b"{\"mcpServers\":{}}").unwrap();
        symlink(&outside, home.join(".codex")).unwrap();
        symlink(outside.join("config.json"), home.join(".claude.json")).unwrap();
        for client in [Client::Claude, Client::Codex] {
            let report =
                inspect_profile_registration(client, &root, Path::new("/unused"), "codex").unwrap();
            assert_eq!(report["status"], "unavailable");
            assert_eq!(report["reason"], "symlink_target_rejected");
        }
        assert_eq!(
            fs::read(outside.join("config.toml")).unwrap(),
            b"[mcp_servers]\n"
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn dry_run_and_errors_never_render_existing_secrets() {
        let secret = "never-render-this-secret";
        let entry = json!({
            "command": "/bin/mmcg",
            "args": ["serve"],
            "env": {"TOKEN": secret},
            "unknown": secret,
        });
        let rendered = serde_json::to_string(&redact_entry(&entry)).unwrap();
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("<redacted>"));
        let error =
            parse_json_unique(br#"{"secret":"never-render-this-secret","x":1,"x":2}"#).unwrap_err();
        assert!(!error.contains(secret));
    }

    #[test]
    fn every_outcome_prints_redacted_plan_summary() {
        let request = Request {
            client: Client::Continue,
            scope: Scope::User,
            root: PathBuf::from("/trusted/root"),
            config: None,
            write: false,
            remove: false,
            force: false,
        };
        let secret = "summary-secret";
        let entry = json!({
            "command": "/trusted/mmcg",
            "args": ["serve"],
            "env": {"TOKEN": secret},
        });
        for (outcome, label) in [
            (Outcome::DryRun, "dry_run"),
            (Outcome::Wrote, "wrote"),
            (Outcome::NoChange, "no_change"),
            (Outcome::RefusedOverwrite, "refused"),
            (Outcome::Error, "error"),
        ] {
            let summary = render_plan_summary(&request, "user-config", "install", &entry, outcome);
            assert!(summary.contains("client=continue"));
            assert!(summary.contains("scope=user"));
            assert!(summary.contains("target=user-config"));
            assert!(summary.contains("action=install"));
            assert!(summary.contains(&format!("outcome={label}")));
            assert!(summary.contains("<redacted>"));
            assert!(!summary.contains(secret));
        }
    }

    #[test]
    fn continue_entry_uses_the_official_standalone_schema() {
        let entry = json!({
            "command": "/trusted/mmcg",
            "args": ["serve"],
        });

        assert_eq!(
            continue_entry(&entry),
            json!({
                "name": "Mastermind MCP",
                "version": "1.0.0",
                "schema": "v1",
                "mcpServers": [{
                    "name": "mmcg",
                    "command": "/trusted/mmcg",
                    "args": ["serve"],
                }],
            })
        );
    }

    #[test]
    fn continue_removes_only_owned_shape_and_force_backs_up_customized_content() {
        let _canonical_entry = TestCanonicalEntryGuard::new(json!({
            "command": "/bin/mmcg",
            "args": ["serve"],
        }));
        let root = tmp("continue-owned");
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let _home = TestHomeDirGuard::new(home.clone());
        let target = root.join(".continue/mcpServers/mastermind.yaml");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "schema: 1\nowner: someone-else\nsecret: hidden\n").unwrap();
        let mut request = Request {
            client: Client::Continue,
            scope: Scope::Project,
            root: root.clone(),
            config: None,
            write: true,
            remove: true,
            force: false,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::RefusedOverwrite
        );
        assert!(target.exists());
        request.force = true;
        request.remove = false;
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Wrote
        );
        let backups = fs::read_dir(home.join(".mastermind/setup-backups"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(backups.len(), 1);
        assert!(fs::read_to_string(backups[0].path())
            .unwrap()
            .contains("hidden"));
        request.force = false;
        request.remove = true;
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Wrote
        );
        assert!(!target.exists());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn read_capped_rejects_input_over_two_mib() {
        let root = tmp("read-capped-limit");
        let target = root.join("config.json");
        fs::write(&target, vec![b'x'; CONFIG_MAX_BYTES + 1]).unwrap();
        assert_eq!(read_capped(&target).unwrap_err(), "config_too_large");
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn read_capped_rejects_a_symlink_without_reading_its_target() {
        use std::os::unix::fs::symlink;

        let root = tmp("read-capped-link");
        let victim = root.join("private.json");
        let target = root.join("config.json");
        fs::write(&victim, b"private").unwrap();
        symlink(&victim, &target).unwrap();

        assert_eq!(read_capped(&target).unwrap_err(), "symlink_target_rejected");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn safe_replace_rejects_symlinked_parent() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = tmp("safe-replace-parent-link");
            let real_parent = root.join("real");
            let linked_parent = root.join("linked");
            fs::create_dir_all(&real_parent).unwrap();
            symlink(&real_parent, &linked_parent).unwrap();
            let target = linked_parent.join("config.json");
            assert_eq!(
                safe_replace(&target, None, b"body").unwrap_err(),
                "symlink_target_rejected"
            );
            assert!(!real_parent.join("config.json").exists());
            fs::remove_dir_all(root).ok();
        }
    }

    #[test]
    fn safe_replace_preserves_unix_mode_and_cleans_unique_temp() {
        let root = tmp("safe-replace-mode");
        let target = root.join("config.json");
        fs::write(&target, b"before").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let observed = read_config_snapshot(&target).unwrap().unwrap();
        safe_replace(&target, Some(&observed), b"after").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        let stale = read_config_snapshot(&target).unwrap().unwrap();
        fs::write(&target, b"changed").unwrap();
        assert_eq!(
            safe_replace(&target, Some(&stale), b"rejected").unwrap_err(),
            "config_changed_concurrently"
        );
        let temp_prefix = ".mastermind-atomic-";
        let temp_files = fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(temp_prefix))
            })
            .count();
        assert_eq!(temp_files, 0);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn private_backup_directory_and_file_modes_are_restrictive() {
        let root = tmp("private-backup-modes");
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let _home = TestHomeDirGuard::new(home.clone());
        let backup = backup_private(&root.join("config.json"), b"private").unwrap();
        assert_eq!(fs::read(&backup).unwrap(), b"private");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let directory_mode = fs::metadata(backup.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
            assert_eq!(directory_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn private_backup_uses_a_safe_label_for_non_utf8_sources() {
        use std::os::unix::ffi::OsStringExt;

        let root = tmp("private-backup-native-name");
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let _home = TestHomeDirGuard::new(home);
        let source = root.join(std::ffi::OsString::from_vec(b"config-\xff.json".to_vec()));

        let backup = backup_private(&source, b"private").unwrap();

        assert_eq!(fs::read(&backup).unwrap(), b"private");
        assert!(backup
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("config-")));
        fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn private_backup_rejects_a_linked_backup_directory() {
        use std::os::unix::fs::symlink;

        let root = tmp("private-backup-link");
        let home = root.join("home");
        let outside = root.join("outside");
        fs::create_dir_all(home.join(".mastermind")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, home.join(".mastermind/setup-backups")).unwrap();
        let _home = TestHomeDirGuard::new(home);

        assert_eq!(
            backup_private(&root.join("config.json"), b"private").unwrap_err(),
            "backup_directory_failed"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn safe_replace_rejects_symlinks_and_detects_lost_update() {
        let root = tmp("safe-replace");
        let target = root.join("config.json");
        fs::write(&target, b"before").unwrap();
        let observed = read_config_snapshot(&target).unwrap().unwrap();
        fs::write(&target, b"changed").unwrap();
        assert_eq!(
            safe_replace(&target, Some(&observed), b"after").unwrap_err(),
            "config_changed_concurrently"
        );
        assert_eq!(fs::read(&target).unwrap(), b"changed");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("link.json");
            symlink(&target, &link).unwrap();
            assert_eq!(
                safe_replace(&link, None, b"after").unwrap_err(),
                "symlink_target_rejected"
            );
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn safe_replace_rejects_a_same_byte_file_replacement() {
        let root = tmp("safe-replace-replacement");
        let target = root.join("config.json");
        let replacement = root.join("replacement.json");
        fs::write(&target, b"same bytes").unwrap();
        let observed = read_config_snapshot(&target).unwrap().unwrap();
        fs::write(&replacement, b"same bytes").unwrap();
        fs::remove_file(&target).unwrap();
        fs::rename(&replacement, &target).unwrap();

        assert_eq!(
            safe_replace(&target, Some(&observed), b"after").unwrap_err(),
            "config_changed_concurrently"
        );
        assert_eq!(fs::read(&target).unwrap(), b"same bytes");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn safe_remove_rejects_a_same_byte_file_replacement() {
        let root = tmp("safe-remove-replacement");
        let target = root.join("config.json");
        let replacement = root.join("replacement.json");
        fs::write(&target, b"same bytes").unwrap();
        let observed = read_config_snapshot(&target).unwrap().unwrap();
        fs::write(&replacement, b"same bytes").unwrap();
        fs::remove_file(&target).unwrap();
        fs::rename(&replacement, &target).unwrap();

        assert_eq!(
            safe_remove(&target, Some(&observed)).unwrap_err(),
            "config_changed_concurrently"
        );
        assert_eq!(fs::read(&target).unwrap(), b"same bytes");
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn native_matching_is_structural_not_substring_based() {
        let entry = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let claude = bounded_stdout(b"Command: /bin/mmcg\nArgs: serve\n", false);
        assert!(matches!(
            native_matches(Client::Claude, &claude, &entry).unwrap(),
            NativeState::Canonical(_)
        ));
        let claude_superset =
            bounded_stdout(b"Command: /bin/mmcg-custom\nArgs: serve --extra\n", false);
        assert!(matches!(
            native_matches(Client::Claude, &claude_superset, &entry).unwrap(),
            NativeState::Customized(_)
        ));

        let codex = bounded_stdout(
            br#"{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"]}}"#,
            false,
        );
        assert!(matches!(
            native_matches(Client::Codex, &codex, &entry).unwrap(),
            NativeState::Canonical(_)
        ));
        let codex_superset = bounded_stdout(
            br#"{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg-custom","args":["serve","--extra"]}}"#,
            false,
        );
        assert!(matches!(
            native_matches(Client::Codex, &codex_superset, &entry).unwrap(),
            NativeState::Customized(_)
        ));
        let codex_disabled = bounded_stdout(
            br#"{"name":"mmcg","enabled":false,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"]}}"#,
            false,
        );
        assert!(matches!(
            native_matches(Client::Codex, &codex_disabled, &entry).unwrap(),
            NativeState::Customized(_)
        ));
    }

    #[test]
    fn native_profile_client_requires_exact_environment_and_default_visible_settings() {
        let base = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let expected = json!({
            "command": "/bin/mmcg", "args": ["serve"],
            "env": {"MMCG_PROFILE_CLIENT": "codex"},
        });
        let plain = b"  Scope: User config\n  Command: /bin/mmcg\n  Args: serve\n";
        assert!(matches!(
            native_matches(Client::Claude, &bounded_stdout(plain, false), &expected).unwrap(),
            NativeState::ProfileUpgrade(_)
        ));
        let canonical = b"  Scope: User config\n  Command: /bin/mmcg\n  Args: serve\n  Environment:\n    MMCG_PROFILE_CLIENT=codex\n";
        assert!(matches!(
            native_matches(Client::Claude, &bounded_stdout(canonical, false), &expected).unwrap(),
            NativeState::Canonical(_)
        ));
        for customization in [
            "  Environment:\n    MMCG_PROFILE_CLIENT=other\n",
            "  Environment:\n    MMCG_PROFILE_CLIENT=codex\n    TOKEN=private\n",
            "  Environment:\n    MMCG_PROFILE_CLIENT=codex \n",
            "  Environment:\n    MMCG_PROFILE_CLIENT=codex\n    MMCG_PROFILE_CLIENT=codex\n",
            "  Environment:\nMMCG_PROFILE_CLIENT=codex\n",
            "  Timeout: 10000ms\n",
            "  Scope: Project config\n",
        ] {
            let body = format!("{}{}", String::from_utf8_lossy(plain), customization);
            let output = bounded_stdout(body.as_bytes(), false);
            assert!(
                matches!(
                    native_matches(Client::Claude, &output, &expected).unwrap(),
                    NativeState::Customized(_)
                ),
                "{customization}"
            );
            assert!(
                matches!(
                    native_matches(Client::Claude, &output, &base).unwrap(),
                    NativeState::Customized(_)
                ),
                "foreign audience or extra settings must be customized without a proposed env: {customization}"
            );
        }
        let matching = b"  Scope: User config\n  Command: /bin/mmcg\n  Args: serve\n  Environment:\n    MMCG_PROFILE_CLIENT=claude\n";
        assert!(matches!(
            native_matches(Client::Claude, &bounded_stdout(matching, false), &base).unwrap(),
            NativeState::Canonical(_)
        ));
        assert!(matches!(
            native_matches(Client::Claude, &bounded_stdout(plain, false), &base).unwrap(),
            NativeState::Canonical(_)
        ));
        let mut codex = json!({
            "name": "mmcg", "enabled": true,
            "transport": {"type": "stdio", "command": "/bin/mmcg", "args": ["serve"],
                "env": null, "env_vars": [], "cwd": null},
            "startup_timeout_sec": null, "tool_timeout_sec": null,
            "disabled_reason": null, "auth_status": "unsupported",
        });
        let classify = |server: &Value| {
            native_matches(
                Client::Codex,
                &bounded_stdout(&serde_json::to_vec(server).unwrap(), false),
                &expected,
            )
            .unwrap()
        };
        assert!(matches!(classify(&codex), NativeState::ProfileUpgrade(_)));
        codex["transport"]["env"] = expected["env"].clone();
        assert!(matches!(classify(&codex), NativeState::Canonical(_)));
        for (pointer, value) in [
            ("/transport/env", json!({"MMCG_PROFILE_CLIENT": "other"})),
            (
                "/transport/env",
                json!({"MMCG_PROFILE_CLIENT": "codex", "TOKEN": "secret"}),
            ),
            ("/transport/env", json!({"MMCG_PROFILE_CLIENT": 1})),
            ("/transport/env_vars", json!(["MMCG_PROFILE_CLIENT"])),
            ("/transport/cwd", json!("/other/project")),
            ("/tool_timeout_sec", json!(60)),
        ] {
            let mut changed = codex.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(
                matches!(classify(&changed), NativeState::Customized(_)),
                "{pointer}"
            );
            let classify_base = |server: &Value| {
                native_matches(
                    Client::Codex,
                    &bounded_stdout(&serde_json::to_vec(server).unwrap(), false),
                    &base,
                )
                .unwrap()
            };
            assert!(
                matches!(classify_base(&changed), NativeState::Customized(_)),
                "codex {pointer} must stay customized without a proposed env"
            );
        }
        let mut matching = json!({
            "name": "mmcg", "enabled": true,
            "transport": {"type": "stdio", "command": "/bin/mmcg", "args": ["serve"],
                "env": {"MMCG_PROFILE_CLIENT": "codex"}, "env_vars": [], "cwd": null},
            "startup_timeout_sec": null, "tool_timeout_sec": null,
            "disabled_reason": null, "auth_status": "unsupported",
        });
        let classify_base = |server: &Value| {
            native_matches(
                Client::Codex,
                &bounded_stdout(&serde_json::to_vec(server).unwrap(), false),
                &base,
            )
            .unwrap()
        };
        assert!(matches!(
            classify_base(&matching),
            NativeState::Canonical(_)
        ));
        matching["transport"]["env"] = json!({});
        assert!(matches!(
            classify_base(&matching),
            NativeState::Canonical(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn native_profile_client_migrates_rechecks_and_preserves_conflicting_audience() {
        let _entry = TestCanonicalEntryGuard::new(json!({
            "command": "/bin/mmcg", "args": ["serve"],
        }));
        let root = tmp("native-profile-client");
        let request_root = tmp("native-profile-project");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let _native = TestNativeBinGuard::new(bin.clone());
        let script = r#"#!/bin/sh
state=legacy
if [ -f "$0.state" ]; then read -r state < "$0.state" || :; fi
case "$2" in
  get)
    [ "$state" != removed ] || exit 1
    printf '  Scope: User config\n  Type: stdio\n  Command: /bin/mmcg\n  Args: serve\n'
    [ "$state" = legacy ] || printf '  Environment:\n    MMCG_PROFILE_CLIENT=%s\n' "$state"
    ;;
  list)
    if [ "$state" = removed ]; then printf '[]\n'; exit 0; fi
    if [ "$state" = legacy ]; then environment=null; else environment="{\"MMCG_PROFILE_CLIENT\":\"$state\"}"; fi
    printf '[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"],"env":%s,"env_vars":[],"cwd":null}}]\n' "$environment"
    ;;
  remove)
    printf 'remove\n' >> "$0.mutations"
    printf 'removed\n' > "$0.state"
    ;;
  add)
    printf 'add\n' >> "$0.mutations"
    printf '%s\n' "$@" > "$0.argv"
    audience=
    for arg in "$@"; do
      [ "$arg" != -- ] || break
      case "$arg" in MMCG_PROFILE_CLIENT=*) audience=${arg#MMCG_PROFILE_CLIENT=};; esac
    done
    [ -n "$audience" ] || exit 2
    printf '%s\n' "$audience" > "$0.state"
    ;;
  *) exit 2;;
esac
"#;
        for client in [Client::Claude, Client::Codex] {
            let name = client_label(client);
            let executable = bin.join(name);
            crate::test_executable::write_executable(&executable, script);
            let mut request = Request {
                client,
                scope: Scope::User,
                root: request_root.clone(),
                config: None,
                write: false,
                remove: false,
                force: false,
            };
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), Some(name)),
                Outcome::DryRun
            );
            let mutations = bin.join(format!("{name}.mutations"));
            assert!(!mutations.exists());
            request.write = true;
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), Some(name)),
                Outcome::Wrote
            );
            let recorded = fs::read_to_string(bin.join(format!("{name}.argv"))).unwrap();
            let args = recorded.lines().collect::<Vec<_>>();
            let separator = args.iter().position(|arg| *arg == "--").unwrap();
            assert_eq!(
                &args[separator - 2..separator],
                ["--env", &format!("MMCG_PROFILE_CLIENT={name}")]
            );
            assert_eq!(&args[separator + 1..], ["/bin/mmcg", "serve"]);
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), Some(name)),
                Outcome::NoChange
            );
            fs::write(bin.join(format!("{name}.state")), b"other\n").unwrap();
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), Some(name)),
                Outcome::RefusedOverwrite
            );
            let expected = if client == Client::Codex {
                "add\n"
            } else {
                "remove\nadd\n"
            };
            assert_eq!(fs::read_to_string(mutations).unwrap(), expected, "{name}");
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::RefusedOverwrite,
                "{name} a foreign audience is customized, not current, without --profile-client"
            );
            assert_eq!(
                fs::read_to_string(bin.join(format!("{name}.state")))
                    .unwrap()
                    .trim(),
                "other"
            );
        }
        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(request_root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn native_force_without_profile_client_keeps_or_drops_the_saved_audience() {
        let _entry = TestCanonicalEntryGuard::new(json!({
            "command": "/bin/mmcg", "args": ["serve"],
        }));
        let root = tmp("native-force-audience");
        let request_root = tmp("native-force-audience-project");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let _native = TestNativeBinGuard::new(bin.clone());
        let script = r#"#!/bin/sh
name=$(basename "$0")
state=legacy
if [ -f "$0.state" ]; then read -r state < "$0.state" || :; fi
case "$2" in
  get)
    [ "$state" != removed ] || exit 1
    printf '  Scope: User config\n  Command: /bin/mmcg\n  Args: serve\n'
    case "$state" in
      matching)
        printf '  Timeout: 10000ms\n  Environment:\n    MMCG_PROFILE_CLIENT=%s\n' "$name"
        ;;
      foreign)
        printf '  Environment:\n    MMCG_PROFILE_CLIENT=other\n'
        ;;
      kept)
        printf '  Environment:\n    MMCG_PROFILE_CLIENT=%s\n' "$name"
        ;;
    esac
    ;;
  list)
    if [ "$state" = removed ]; then printf '[]\n'; exit 0; fi
    extra=null
    case "$state" in
      matching)
        environment="{\"MMCG_PROFILE_CLIENT\":\"$name\"}"
        extra=60
        ;;
      foreign)
        environment='{"MMCG_PROFILE_CLIENT":"other"}'
        ;;
      kept)
        environment="{\"MMCG_PROFILE_CLIENT\":\"$name\"}"
        ;;
      *)
        environment=null
        ;;
    esac
    printf '[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"],"env":%s,"env_vars":[],"cwd":null},"tool_timeout_sec":%s}]\n' "$environment" "$extra"
    ;;
  remove)
    printf 'remove\n' >> "$0.mutations"
    printf 'removed\n' > "$0.state"
    ;;
  add)
    printf 'add\n' >> "$0.mutations"
    printf '%s\n' "$@" > "$0.argv"
    audience=
    for arg in "$@"; do
      [ "$arg" != -- ] || break
      case "$arg" in MMCG_PROFILE_CLIENT=*) audience=${arg#MMCG_PROFILE_CLIENT=};; esac
    done
    if [ -n "$audience" ]; then printf 'kept\n' > "$0.state"
    else printf 'bare\n' > "$0.state"
    fi
    ;;
  *) exit 2;;
esac
"#;
        for client in [Client::Claude, Client::Codex] {
            let name = client_label(client);
            let executable = bin.join(name);
            crate::test_executable::write_executable(&executable, script);
            let mut request = Request {
                client,
                scope: Scope::User,
                root: request_root.clone(),
                config: None,
                write: false,
                remove: false,
                force: false,
            };
            fs::write(bin.join(format!("{name}.state")), b"matching\n").unwrap();
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::RefusedOverwrite,
                "{name} matching customized entry should be refused without --force"
            );
            request.force = true;
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::DryRun,
                "{name}"
            );
            let note = super::audience_drop_note(
                Some(&json!({"env": {"MMCG_PROFILE_CLIENT": name}})),
                &json!({"command": "/bin/mmcg", "args": ["serve"], "env": {"MMCG_PROFILE_CLIENT": name}}),
            );
            assert!(
                note.is_none(),
                "{name}: keeping a matching audience should not warn"
            );
            request.write = true;
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::Wrote,
                "{name}"
            );
            let recorded = fs::read_to_string(bin.join(format!("{name}.argv"))).unwrap();
            assert!(
                recorded.contains(&format!("MMCG_PROFILE_CLIENT={name}")),
                "{name} should keep the matching audience: {recorded}"
            );
            assert_eq!(
                fs::read_to_string(bin.join(format!("{name}.state")))
                    .unwrap()
                    .trim(),
                "kept"
            );
            fs::write(bin.join(format!("{name}.state")), b"foreign\n").unwrap();
            request.write = false;
            request.force = false;
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::RefusedOverwrite,
                "{name} foreign audience should be refused without --force"
            );
            let hint = super::refused_overwrite_hint(
                &request,
                Some(&json!({"env": {"MMCG_PROFILE_CLIENT": "other"}})),
                &json!({"command": "/bin/mmcg", "args": ["serve"]}),
            );
            assert!(hint.contains("MMCG_PROFILE_CLIENT=other"), "{hint}");
            assert!(
                hint.contains("Pass --profile-client to keep an audience"),
                "{hint}"
            );
            request.force = true;
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::DryRun,
                "{name}"
            );
            request.write = true;
            assert_eq!(
                run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
                Outcome::Wrote,
                "{name}"
            );
            let recorded = fs::read_to_string(bin.join(format!("{name}.argv"))).unwrap();
            assert!(
                !recorded.contains("MMCG_PROFILE_CLIENT="),
                "{name} should drop a foreign audience: {recorded}"
            );
            assert_eq!(
                fs::read_to_string(bin.join(format!("{name}.state")))
                    .unwrap()
                    .trim(),
                "bare"
            );
            fs::remove_file(bin.join(format!("{name}.mutations"))).ok();
            fs::remove_file(bin.join(format!("{name}.argv"))).ok();
            fs::remove_file(bin.join(format!("{name}.state"))).ok();
        }
        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(request_root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn bounded_setup_command_pins_cwd_and_rejects_unbounded_deadlines() {
        let root = tmp("bounded-command-cwd");
        let args = vec![
            "-c".into(),
            "printf '%s\\n' \"$PWD\" \"$1\"".into(),
            "test".into(),
            "literal; $(not-a-command)".into(),
        ];
        let result =
            run_bounded_command(Path::new("/bin/sh"), &args, &root, Duration::from_secs(1))
                .unwrap();
        assert!(result.success);
        assert!(!result.stdout_truncated && !result.stderr_truncated);
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            format!("{}\nliteral; $(not-a-command)\n", root.display())
        );
        for timeout in [Duration::ZERO, Duration::from_secs(61)] {
            assert_eq!(
                run_bounded_command(Path::new("/bin/sh"), &args, &root, timeout).unwrap_err(),
                "command_timeout_invalid"
            );
        }
        assert_eq!(
            run_bounded_command(Path::new("sh"), &args, &root, Duration::from_secs(1)).unwrap_err(),
            "command_program_must_be_absolute"
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn codex_list_requires_one_structurally_valid_mmcg_entry() {
        let entry = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let canonical = bounded_stdout(
            br#"[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"]}}]"#,
            false,
        );
        assert!(matches!(
            codex_list_matches(&canonical, &entry).unwrap(),
            NativeState::Canonical(_)
        ));
        let absent = bounded_stdout(b"[]", false);
        assert!(matches!(
            codex_list_matches(&absent, &entry).unwrap(),
            NativeState::Absent
        ));
        let duplicate = bounded_stdout(
            br#"[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"]}},{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"]}}]"#,
            false,
        );
        assert_eq!(
            codex_list_matches(&duplicate, &entry).unwrap_err(),
            "native_parse_failed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;

            let failed = BoundedOutput {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: b"[]".to_vec(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            };
            assert_eq!(
                codex_list_matches(&failed, &entry).unwrap_err(),
                "native_inspect_failed"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_codex_replacement_never_removes_or_replays_the_old_entry() {
        let _entry =
            TestCanonicalEntryGuard::new(json!({"command": "/bin/mmcg", "args": ["serve"]}));
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        let project = temp.path().join("project");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&project).unwrap();
        let _native = TestNativeBinGuard::new(bin.clone());
        let script = r#"#!/bin/sh
case "$2" in
  list)
    printf '[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/old","args":["serve"]}}]\n'
    ;;
  add|remove)
    printf '%s\n' "$2" >> "$0.mutations"
    [ "$2" = remove ]
    ;;
  *) exit 2;;
esac
"#;
        crate::test_executable::write_executable(bin.join("codex"), script);
        let request = Request {
            client: Client::Codex,
            scope: Scope::User,
            root: project,
            config: None,
            write: true,
            remove: false,
            force: true,
        };
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Error
        );
        assert_eq!(
            fs::read_to_string(bin.join("codex.mutations")).unwrap(),
            "add\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_claude_add_restores_the_replaced_registration() {
        let _entry = TestCanonicalEntryGuard::new(json!({
            "command": "/bin/mmcg", "args": ["serve"],
        }));
        let root = tmp("native-restore");
        let request_root = tmp("native-restore-project");
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let _native = TestNativeBinGuard::new(bin.clone());
        // Only the prior `/bin/old serve --verbose` entry can be added back.
        // The `.restore-fails` file makes that restore fail as well.
        let script = r#"#!/bin/sh
state=old
if [ -f "$0.state" ]; then read -r state < "$0.state" || :; fi
case "$2" in
  get)
    [ "$state" != removed ] || exit 1
    printf '  Scope: User config\n  Type: stdio\n  Command: /bin/old\n  Args: serve --verbose\n'
    ;;
  remove) printf 'removed\n' > "$0.state" ;;
  add)
    printf '%s\n' "$@" > "$0.argv"
    for arg in "$@"; do
      if [ "$arg" = /bin/old ] && [ ! -f "$0.restore-fails" ]; then
        printf 'old\n' > "$0.state"
        exit 0
      fi
    done
    exit 1
    ;;
  *) exit 2;;
esac
"#;
        let entry = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let client = Client::Claude;
        let program = bin.join("claude");
        crate::test_executable::write_executable(&program, script);
        let identity = ExecutableIdentity::capture(&program).unwrap();
        let state = bin.join("claude.state");
        let request = Request {
            client,
            scope: Scope::User,
            root: request_root.clone(),
            config: None,
            write: true,
            remove: false,
            force: true,
        };
        let failed_add = || {
            let _ = fs::remove_file(&state);
            let prior = native_inspect(client, &program, &identity, &entry).unwrap();
            run_native_checked(client, &program, &identity, &native_remove_args(client)).unwrap();
            restore_claude_after_failed_add(&program, &identity, &entry, &prior)
        };

        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Error
        );
        assert_eq!(fs::read_to_string(&state).unwrap(), "old\n");
        let argv = fs::read_to_string(bin.join("claude.argv")).unwrap();
        assert!(argv.ends_with("--\n/bin/old\nserve\n--verbose\n"), "{argv}");
        assert_eq!(failed_add(), "native_add_failed_restored");

        fs::write(bin.join("claude.restore-fails"), b"").unwrap();
        fs::remove_file(&state).unwrap();
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Error
        );
        assert_eq!(fs::read_to_string(&state).unwrap(), "removed\n");
        assert_eq!(failed_add(), "native_add_failed_not_restored");
        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(request_root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn native_writes_require_observed_postconditions() {
        let _entry =
            TestCanonicalEntryGuard::new(json!({"command": "/bin/mmcg", "args": ["serve"]}));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let project = root.join("project");
        fs::create_dir(&project).unwrap();
        let _home = TestHomeDirGuard::new(root.to_path_buf());
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let executable = bin.join("codex");
        crate::test_executable::write_executable(
            &executable,
            r#"#!/bin/sh
[ "$PWD" -ef "${0%/bin/codex}" ] || exit 1
case "$2" in
  list)
    if [ -f "$0.state" ]; then
      printf '[{"name":"mmcg","enabled":true,"transport":{"type":"stdio","command":"/bin/mmcg","args":["serve"]}}]\n'
    else
      printf '[]\n'
    fi
    ;;
  add|remove) printf '%s\n' "$2" >> "$0.mutations" ;;
  *) exit 2;;
esac
"#,
        );
        let _native_bin = TestNativeBinGuard::new(bin);
        let mut request = Request {
            client: Client::Codex,
            scope: Scope::User,
            root: project,
            config: None,
            write: true,
            remove: false,
            force: false,
        };

        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Error
        );

        fs::write(executable.with_extension("state"), b"canonical").unwrap();
        request.remove = true;
        assert_eq!(
            run_with_profile_client(&request, Path::new("/bin/mmcg"), None),
            Outcome::Error
        );
        assert_eq!(
            fs::read_to_string(executable.with_extension("mutations")).unwrap(),
            "add\nremove\n"
        );
    }

    #[test]
    fn native_state_rejects_truncation_and_detects_tail_change() {
        let entry = json!({"command": "/bin/mmcg", "args": ["serve"]});
        let truncated = bounded_stdout(b"Command: /bin/mmcg\nArgs: serve\n", true);
        assert_eq!(
            native_matches(Client::Claude, &truncated, &entry).unwrap_err(),
            "native_output_truncated"
        );

        let first = native_matches(
            Client::Claude,
            &bounded_stdout(b"Command: /bin/mmcg\nArgs: serve\n", false),
            &entry,
        )
        .unwrap();
        let changed = native_matches(
            Client::Claude,
            &bounded_stdout(b"Command: /bin/mmcg\nArgs: serve --tail\n", false),
            &entry,
        )
        .unwrap();
        assert_ne!(first, changed);
    }

    #[test]
    fn native_runner_preserves_argv_without_shell_interpolation() {
        #[cfg(unix)]
        {
            let root = tmp("native-argv");
            let script = root.join("capture");
            let output = root.join("argv");
            let marker = root.join("interpolated");
            fs::write(
                &script,
                "#!/bin/sh\nout=$1\nshift\nprintf '%s\\n' \"$@\" > \"$out\"\n",
            )
            .unwrap();
            let args = vec![
                output.to_string_lossy().into_owned(),
                format!("; touch {}", marker.display()),
                format!("$(touch {})", marker.display()),
                "space value".into(),
            ];
            let mut shell_args = vec![script.to_string_lossy().into_owned()];
            shell_args.extend(args.clone());
            assert!(run_bounded(Path::new("/bin/sh"), &shell_args)
                .unwrap()
                .status
                .success());
            assert_eq!(
                fs::read_to_string(output)
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>(),
                args[1..]
            );
            assert!(!marker.exists());
            fs::remove_dir_all(root).ok();
        }
    }

    #[test]
    fn native_executable_identity_change_is_rejected_before_mutation() {
        #[cfg(unix)]
        {
            let root = tmp("native-identity");
            let script = root.join("native");
            let replacement = root.join("replacement");
            let marker = root.join("mutated");
            let body = "#!/bin/sh\n: > \"$1\"\n";
            crate::test_executable::write_executable(&script, body);
            let identity = ExecutableIdentity::capture(&script).unwrap();
            crate::test_executable::write_executable(&replacement, body);
            fs::rename(replacement, &script).unwrap();
            assert_eq!(
                run_native_checked(
                    Client::Claude,
                    &script,
                    &identity,
                    &[marker.to_string_lossy().into_owned()]
                )
                .unwrap_err(),
                "native_executable_changed"
            );
            assert!(!marker.exists());
            fs::remove_dir_all(root).ok();
        }
    }

    #[test]
    fn native_normal_exit_cleans_descendant_holding_pipes_open() {
        #[cfg(unix)]
        {
            let started = Instant::now();
            let output = run_bounded(
                Path::new("/bin/sh"),
                &["-c".into(), "sleep 5 &\necho $!\nexit 0\n".into()],
            )
            .unwrap();
            let pid: u32 = String::from_utf8(output.stdout)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(output.status.success());
            assert!(started.elapsed() < Duration::from_secs(1));
            let check = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            assert!(
                !check.status.success()
                    || String::from_utf8_lossy(&check.stdout)
                        .trim()
                        .starts_with('Z')
            );
        }
    }

    #[test]
    fn native_runner_bounds_output_and_kills_timeout() {
        #[cfg(unix)]
        {
            // Execute the stable interpreter. A concurrent fork can retain a
            // newly written script's writable descriptor until exec on Linux.
            let output = run_bounded(
                Path::new("/bin/sh"),
                &[
                    "-c".into(),
                    "head -c 70000 /dev/zero\nhead -c 70000 /dev/zero >&2\n".into(),
                ],
            )
            .unwrap();
            assert_eq!(output.stdout.len(), PROCESS_OUTPUT_MAX_BYTES);
            assert_eq!(output.stderr.len(), PROCESS_OUTPUT_MAX_BYTES);
            assert!(output.stdout_truncated && output.stderr_truncated);

            assert_eq!(
                run_bounded_with_timeout(
                    Path::new("/bin/sh"),
                    &["-c".into(), "while :; do :; done\n".into()],
                    Duration::from_millis(50),
                )
                .unwrap_err(),
                "native_timeout"
            );
        }
    }

    #[test]
    fn all_setup_clients_are_idempotent() {
        let _canonical_entry = TestCanonicalEntryGuard::new(json!({
            "command": "/bin/mmcg",
            "args": ["serve"],
        }));
        let root = tmp("all-idempotent");
        let home = root.join("home");
        fs::create_dir_all(&home).unwrap();
        let _home = TestHomeDirGuard::new(home);
        let mmcg = Path::new("/bin/mmcg");
        let requests = [
            Request {
                client: Client::Claude,
                scope: Scope::Project,
                root: root.join("claude"),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Cursor,
                scope: Scope::Project,
                root: root.join("cursor"),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Cursor,
                scope: Scope::User,
                root: root.join("cursor-user"),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Continue,
                scope: Scope::Project,
                root: root.join("continue"),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Continue,
                scope: Scope::User,
                root: root.join("continue-user"),
                config: None,
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Generic,
                scope: Scope::Project,
                root: root.clone(),
                config: Some(root.join("generic/config.json")),
                write: true,
                remove: false,
                force: false,
            },
            Request {
                client: Client::Generic,
                scope: Scope::User,
                root: root.clone(),
                config: Some(root.join("generic-user/config.json")),
                write: true,
                remove: false,
                force: false,
            },
        ];
        for request in requests {
            assert_eq!(
                run_with_profile_client(&request, mmcg, None),
                Outcome::Wrote
            );
            assert_eq!(
                run_with_profile_client(&request, mmcg, None),
                Outcome::NoChange
            );
        }

        #[cfg(unix)]
        {
            let native_root = tmp("native-request-root");
            let bin = root.join("native-bin");
            fs::create_dir_all(&bin).unwrap();
            for name in ["claude", "codex"] {
                let executable = bin.join(name);
                let script = if name == "claude" {
                    "#!/bin/sh\nSTATE_FILE=\"$0.state\"\nif [ \"$2\" = \"get\" ]; then [ -f \"$STATE_FILE\" ] || exit 1; STATE=\"\"; read -r STATE < \"$STATE_FILE\" || :; [ \"$STATE\" = \"removed\" ] && exit 1; printf 'Command: /bin/mmcg\\nArgs: serve\\n'; exit 0; fi\nif [ \"$2\" = \"add\" ]; then : > \"$STATE_FILE\"; exit 0; fi\nif [ \"$2\" = \"remove\" ]; then printf 'removed\\n' > \"$STATE_FILE\"; exit 0; fi\nexit 1\n"
                } else {
                    "#!/bin/sh\nSTATE_FILE=\"$0.state\"\nif [ \"$2\" = \"list\" ]; then [ \"$3\" = \"--json\" ] || exit 2; [ -f \"$STATE_FILE\" ] || { printf '%s\\n' '[]'; exit 0; }; STATE=\"\"; read -r STATE < \"$STATE_FILE\" || :; [ \"$STATE\" = \"removed\" ] && { printf '%s\\n' '[]'; exit 0; }; printf '%s\\n' '[{\"name\":\"mmcg\",\"enabled\":true,\"transport\":{\"type\":\"stdio\",\"command\":\"/bin/mmcg\",\"args\":[\"serve\"],\"env\":null,\"env_vars\":[],\"cwd\":null}}]'; exit 0; fi\nif [ \"$2\" = \"add\" ]; then : > \"$STATE_FILE\"; exit 0; fi\nif [ \"$2\" = \"remove\" ]; then printf 'removed\\n' > \"$STATE_FILE\"; exit 0; fi\nexit 1\n"
                };
                crate::test_executable::write_executable(&executable, script);
            }
            for client in [Client::Claude, Client::Codex] {
                let name = client_label(client);
                let state = bin.join(format!("{name}.state"));
                let _native_bin = TestNativeBinGuard::new(bin.clone());
                let request = Request {
                    client,
                    scope: Scope::User,
                    root: native_root.clone(),
                    config: None,
                    write: true,
                    remove: false,
                    force: false,
                };
                assert_eq!(
                    run_with_profile_client(&request, mmcg, None),
                    Outcome::Wrote
                );
                assert_eq!(
                    run_with_profile_client(&request, mmcg, None),
                    Outcome::NoChange
                );
                assert!(state.is_file());
            }
            fs::remove_dir_all(native_root).ok();
        }
        fs::remove_dir_all(root).ok();
    }
}
