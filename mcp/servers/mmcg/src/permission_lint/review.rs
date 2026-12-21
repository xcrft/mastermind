use super::{hooks, project, Locations, Severity};
use crate::doctor::{Check, Status};
use crate::{hex, runtime_cache};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const POLICY: &str = "doctor-settings-v1";
const STORE: &str = "doctor-reviews";
const INCOMPLETE: &str = "Cannot review incomplete or failing settings. Check permission rules and client hooks with `mastermind doctor`.";
const UNSAFE: &str = "Cannot access a private settings review in ~/.mastermind/doctor-reviews. Check ownership, links and permissions.";

#[derive(Default)]
pub(super) struct Scan {
    pub managed: Vec<(String, PathBuf)>,
    pub plugins: Vec<(String, PathBuf)>,
    pub incomplete: bool,
    sources: BTreeMap<String, Option<String>>,
    findings: Vec<String>,
}

fn valid_environment(policy: &toml::Value) -> bool {
    policy.is_table()
        && policy.get("inherit").is_none_or(toml::Value::is_str)
        && policy
            .get("ignore_default_excludes")
            .is_none_or(toml::Value::is_bool)
        && policy.get("set").is_none_or(|v| {
            v.as_table()
                .is_some_and(|m| m.values().all(toml::Value::is_str))
        })
        && ["exclude", "filters", "include_only"].iter().all(|key| {
            policy.get(*key).is_none_or(|v| {
                v.is_table()
                    || v.as_array()
                        .is_some_and(|a| a.iter().all(toml::Value::is_str))
            })
        })
}

fn valid_entries(value: &toml::Value, valid: fn(&serde_json::Value) -> bool) -> bool {
    value.as_table().is_some_and(|map| {
        map.values()
            .all(|entry| serde_json::to_value(entry).is_ok_and(|v| valid(&v)))
    })
}

impl Scan {
    pub fn new(locations: &Locations) -> Self {
        let mut scan = Self::default();
        scan.managed = locations.claude_managed_files(&mut scan);
        scan.plugins = hooks::plugin_directories(locations, &mut scan);
        scan
    }

    pub fn observe(&mut self, path: &Path, bytes: Option<&[u8]>) {
        if self.sources.len() >= 4096 || !path.is_absolute() {
            self.incomplete = true;
            return;
        }
        let source = hex::sha256(path.as_os_str().as_encoded_bytes());
        let digest = bytes.map(hex::sha256);
        if let Some(previous) = self.sources.insert(source, digest.clone()) {
            self.incomplete |= previous != digest;
        }
    }

    pub fn read(&mut self, path: &Path) -> Result<Option<Vec<u8>>, &'static str> {
        let bytes = super::read(path).inspect_err(|_| self.incomplete = true)?;
        self.observe(path, bytes.as_deref());
        Ok(bytes)
    }

    pub fn codex(&mut self, path: &Path) -> Result<Option<toml::Table>, &'static str> {
        let Some(mut table) = hooks::read_toml(path).inspect_err(|_| self.incomplete = true)?
        else {
            self.observe(path, None);
            return Ok(None);
        };
        table.retain(|key, value| {
            let valid = match key {
                "approval_policy" => value.is_str() || value.is_table(),
                "sandbox_mode" | "default_permissions" | "approvals_reviewer" => value.is_str(),
                "sandbox_workspace_write" => {
                    value.is_table() && value.get("network_access").is_none_or(toml::Value::is_bool)
                }
                "shell_environment_policy" => valid_environment(value),
                "apps" => valid_entries(value, project::valid_approval_fields),
                "plugins" => value.as_table().is_some_and(|plugins| {
                    plugins.values().all(|plugin| {
                        plugin.is_table()
                            && plugin.get("mcp_servers").is_none_or(|servers| {
                                valid_entries(servers, project::valid_approval_fields)
                            })
                    })
                }),
                "model_providers" => valid_entries(value, |provider| {
                    provider.is_object()
                        && provider.get("auth").is_none_or(|auth| {
                            auth.is_object()
                                && auth.get("command").is_none_or(project::nonempty_string)
                                && auth.get("args").is_none_or(project::is_string_list)
                        })
                }),
                "hooks" => {
                    value.is_table() && value.get("state").is_none_or(hooks::codex_hook_state)
                }
                "features" => value.as_table().is_some_and(|features| {
                    ["hooks", "codex_hooks"]
                        .iter()
                        .all(|key| features.get(*key).is_none_or(toml::Value::is_bool))
                }),
                "mcp_servers" => valid_entries(value, project::valid_server_fields),
                "notify" => value.as_array().is_some_and(|args| {
                    args.first()
                        .and_then(toml::Value::as_str)
                        .is_some_and(|program| !program.trim().is_empty())
                        && args.iter().all(toml::Value::is_str)
                }),
                _ => return false,
            };
            self.incomplete |= !valid;
            true
        });
        self.observe(
            path,
            Some(&serde_json::to_vec(&table).map_err(|_| "invalid_toml")?),
        );
        Ok(Some(table))
    }

    pub fn entries(&mut self, dir: &Path) -> Vec<std::fs::DirEntry> {
        self.incomplete |= dir.is_symlink();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                self.incomplete |= error.kind() != ErrorKind::NotFound;
                return Vec::new();
            }
        };
        entries
            .filter_map(|entry| entry.inspect_err(|_| self.incomplete = true).ok())
            .collect()
    }

    pub fn record(&mut self, findings: &[(Severity, String)]) {
        for (_, line) in findings {
            if self.findings.len() >= 1024 || line.len() > 512 {
                self.incomplete = true;
                break;
            }
            self.findings.push(crate::terminal::escape(line));
        }
    }
}

#[derive(serde::Serialize)]
pub struct Preview {
    pub id: String,
    pub findings: Vec<String>,
}

struct Diagnostics {
    files: hooks::Files,
    checks: [Check; 2],
    scan: Scan,
}

impl Diagnostics {
    fn collect(locations: &Locations) -> Self {
        let mut scan = Scan::new(locations);
        let files = hooks::scan_files(locations, &mut scan);
        let checks = [
            super::scan_rules(locations, &mut scan),
            hooks::scan_check(&files, &mut scan),
        ];
        Self {
            files,
            checks,
            scan,
        }
    }

    fn id(&self, root: &Path) -> Result<String, &'static str> {
        if self.scan.incomplete || self.checks.iter().any(|check| check.status == Status::Fail) {
            return Err(INCOMPLETE);
        }
        if !self.checks.iter().any(|check| check.status == Status::Warn) {
            return Err("No settings warnings to review.");
        }
        let launcher = std::env::var_os("PATH")
            .and_then(|path| {
                crate::miner::hooks::program_on_path(crate::miner::hooks::LAUNCHER_NAME, &path)
            })
            .and_then(|path| path.canonicalize().ok());
        let binding = (
            POLICY,
            project_key(root),
            launcher,
            &self.scan.sources,
            &self.scan.findings,
        );
        serde_json::to_vec(&binding)
            .map(hex::sha256)
            .map_err(|_| INCOMPLETE)
    }
}

fn project_key(root: &Path) -> String {
    hex::sha256(root.as_os_str().as_encoded_bytes())
}

pub(crate) fn checks(locations: &Locations) -> (hooks::Files, [Check; 2]) {
    let mut report = Diagnostics::collect(locations);
    if let Ok(root) = locations.root.canonicalize() {
        if let Ok(id) = report.id(&root) {
            let saved = directory(&root, false).and_then(|dir| match dir {
                Some(dir) => stored(&dir, &project_key(&root)),
                None => Ok(None),
            });
            for check in &mut report.checks {
                if check.status != Status::Warn {
                    continue;
                }
                match &saved {
                    Ok(Some(value)) if value == &id => {
                        check.status = Status::Ok;
                        check.message.insert_str(0, "reviewed for this project | ");
                        check.hint = None;
                    }
                    Err(_) => check
                        .hint
                        .get_or_insert_default()
                        .push_str(&format!(" {UNSAFE}")),
                    _ => {}
                }
            }
        }
    }
    (report.files, report.checks)
}

pub fn preview(root: &Path) -> Result<Preview, &'static str> {
    let root = root.canonicalize().map_err(|_| INCOMPLETE)?;
    let report = Diagnostics::collect(&Locations::from_environment(&root));
    Ok(Preview {
        id: report.id(&root)?,
        findings: report.scan.findings,
    })
}

type StorageResult<T> = Result<T, Box<dyn std::error::Error>>;

fn directory(root: &Path, create: bool) -> StorageResult<Option<Dir>> {
    let home = std::env::home_dir().ok_or(UNSAFE)?;
    if !home.is_absolute() {
        return Err(UNSAFE.into());
    }
    let home = home.canonicalize()?;
    if home.join(".mastermind").join(STORE).starts_with(root) {
        return Err(UNSAFE.into());
    }
    let mut dir = runtime_cache::home_directory(&home)?;
    runtime_cache::check_directory(&dir, false)?;
    for (name, strict) in [(".mastermind", false), (STORE, true)] {
        if create {
            dir = runtime_cache::directory(&dir, name, strict)?;
        } else {
            dir = match dir.open_dir_nofollow(name) {
                Ok(dir) => dir,
                Err(error)
                    if error.kind() == ErrorKind::NotFound
                        && dir
                            .symlink_metadata(name)
                            .is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
                {
                    return Ok(None)
                }
                Err(error) => return Err(error.into()),
            };
            runtime_cache::check_directory(&dir, strict)?;
        }
    }
    Ok(Some(dir))
}

fn writer(dir: &Dir) -> Result<std::fs::File, &'static str> {
    let lock = runtime_cache::open_file(dir, ".write.lock", true).map_err(|_| UNSAFE)?;
    lock.try_lock()
        .map_err(|_| "Cannot lock settings reviews. Retry after the other writer finishes.")?;
    Ok(lock)
}

fn stored(dir: &Dir, name: &str) -> StorageResult<Option<String>> {
    match dir.symlink_metadata(name) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_file() => return Err(UNSAFE.into()),
        Ok(_) => {}
    }
    let id = String::from_utf8(runtime_cache::read(dir, name, 64)?)?;
    if !hex::is_lower(&id, 64) {
        return Err(UNSAFE.into());
    }
    Ok(Some(id))
}

pub fn accept(root: &Path, id: &str) -> Result<(), &'static str> {
    let root = root.canonicalize().map_err(|_| INCOMPLETE)?;
    if !hex::is_lower(id, 64) {
        return Err("Use the ID from `mastermind doctor --review-settings`.");
    }
    let dir = directory(&root, true).map_err(|_| UNSAFE)?.ok_or(UNSAFE)?;
    let _lock = writer(&dir)?;
    if preview(&root)?.id != id {
        return Err(
            "Settings or project changed. Run `mastermind doctor --review-settings` again.",
        );
    }
    let name = project_key(&root);
    if stored(&dir, &name).map_err(|_| UNSAFE)?.as_deref() == Some(id) {
        return Ok(());
    }
    runtime_cache::replace_private_file(&dir, &name, id.as_bytes()).map_err(|_| UNSAFE)
}

pub fn forget(root: &Path) -> Result<(), &'static str> {
    let root = root.canonicalize().map_err(|_| INCOMPLETE)?;
    let Some(dir) = directory(&root, false).map_err(|_| UNSAFE)? else {
        return Ok(());
    };
    let _lock = writer(&dir)?;
    let name = project_key(&root);
    if stored(&dir, &name).map_err(|_| UNSAFE)?.is_some() {
        dir.remove_file(name).map_err(|_| UNSAFE)?;
    }
    Ok(())
}
