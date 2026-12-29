use super::ChangeImpactError;
use crate::bounded_fs::{read_repository_file, BoundedReadError, ReadControl};
use crate::store::{RustCrateBinding, Store};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

const ENTRYPOINT_LIMIT: usize = 64;
const MANIFEST_BYTES: u64 = 64 * 1024;
const BINDING_LIMIT: usize = 256;

#[derive(Deserialize)]
struct Manifest {
    package: Package,
    lib: Option<Library>,
    #[serde(default)]
    bin: Vec<toml::Table>,
    #[serde(default)]
    dependencies: toml::Table,
    #[serde(default, rename = "dev-dependencies")]
    dev_dependencies: toml::Table,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    autolib: Option<bool>,
    autobins: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Binary {
    pub dir: String,
    pub name: String,
    pub library: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Bindings {
    pub libraries: Vec<RustCrateBinding>,
    pub binaries: Vec<Binary>,
    pub registry_limited: bool,
}

#[derive(Deserialize)]
struct Library {
    name: Option<String>,
    path: Option<String>,
}

impl Manifest {
    fn main_binary(&self) -> Option<String> {
        let mut main = None;
        let mut names = std::collections::BTreeSet::new();
        for target in &self.bin {
            let name = target.get("name")?.as_str()?;
            if !names.insert(name) {
                return None;
            }
            let is_main = match target.get("path") {
                Some(path) => Path::new(path.as_str()?) == Path::new("src/main.rs"),
                None => name == self.package.name,
            };
            if is_main && main.replace(name).is_some() {
                return None;
            }
        }
        let name = main.or_else(|| {
            (self.package.autobins != Some(false) && !names.contains(self.package.name.as_str()))
                .then_some(self.package.name.as_str())
        })?;
        (!name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')))
        .then(|| name.to_owned())
    }

    fn library_name(&self) -> Option<String> {
        if let Some(lib) = &self.lib {
            if lib
                .path
                .as_deref()
                .is_some_and(|p| Path::new(p) != Path::new("src/lib.rs"))
            {
                return None;
            }
            if let Some(name) = &lib.name {
                return Some(name.clone());
            }
        } else if self.package.autolib == Some(false) {
            return None;
        }
        Some(self.package.name.replace('-', "_"))
    }
}

fn dependency_dir(consumer: &str, path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with('/') || path.contains(['\\', ':']) {
        return None;
    }
    let mut parts: Vec<_> = consumer.split_terminator('/').collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.into_iter().map(|name| format!("{name}/")).collect())
}

fn read_manifest(
    root: &Path,
    dir: &str,
    control: ReadControl<'_>,
) -> Result<Option<Manifest>, ChangeImpactError> {
    let path = format!("{dir}Cargo.toml");
    match read_repository_file(
        root,
        Path::new(&path),
        MANIFEST_BYTES,
        MANIFEST_BYTES,
        control,
    ) {
        Ok(file) => Ok(toml::from_slice(&file.bytes).ok()),
        Err(BoundedReadError::Interrupted | BoundedReadError::DeadlineExceeded) => {
            Err(ChangeImpactError::GitTimeout)
        }
        Err(BoundedReadError::SnapshotChanged) => Err(ChangeImpactError::SnapshotChanged),
        Err(_) => Ok(None),
    }
}

pub(super) fn bindings(store: &Store, root: &Path) -> Result<Option<Bindings>, ChangeImpactError> {
    let entries = store
        .rust_entrypoints(ENTRYPOINT_LIMIT + 1)
        .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    if entries.len() > ENTRYPOINT_LIMIT {
        return Ok(None);
    }
    let control = ReadControl {
        deadline: store.request_deadline(),
        interrupted: Some(&|| store.work_interrupted()),
    };
    let mut directories = BTreeMap::new();
    for entry in &entries {
        if let Some(dir) = entry.strip_suffix("src/lib.rs") {
            directories.insert(dir, true);
        } else if let Some(dir) = entry.strip_suffix("src/main.rs") {
            directories.entry(dir).or_insert(false);
        }
    }
    let mut packages = BTreeMap::new();
    for (dir, has_lib) in directories {
        if let Some(manifest) = read_manifest(root, dir, control)? {
            let library = manifest.library_name().filter(|_| has_lib);
            packages.insert(dir, (manifest, library));
        }
    }

    let mut bindings = Bindings::default();
    let mut registry = Vec::new();
    for (consumer, (manifest, library)) in &packages {
        if entries.contains(&format!("{consumer}src/main.rs")) {
            if let Some(name) = manifest.main_binary() {
                bindings.binaries.push(Binary {
                    dir: consumer.to_string(),
                    name,
                    library: library.clone(),
                });
            }
        }
        let mut names = BTreeMap::new();
        let mut external = BTreeMap::new();
        if let Some(name) = library {
            names.insert(name.clone(), Some(consumer.to_string()));
        }
        for (alias, dep) in manifest
            .dependencies
            .iter()
            .chain(&manifest.dev_dependencies)
        {
            if library.is_some() {
                let plain = dep.is_str()
                    || (dep.get("version").is_some_and(toml::Value::is_str)
                        && ["path", "git", "workspace", "package"]
                            .iter()
                            .all(|key| dep.get(*key).is_none()));
                external
                    .entry(alias.replace('-', "_"))
                    .and_modify(|previous| *previous = false)
                    .or_insert(plain);
            }
            let Some(path) = dep.get("path").and_then(toml::Value::as_str) else {
                continue;
            };
            let Some(dir) = dependency_dir(consumer, path) else {
                continue;
            };
            let Some((provider, Some(lib))) = packages.get(dir.as_str()) else {
                continue;
            };
            let package = dep.get("package").and_then(toml::Value::as_str);
            if package.unwrap_or(alias) != provider.package.name {
                continue;
            }
            let name = if package.is_some() {
                alias.replace('-', "_")
            } else {
                lib.clone()
            };
            names
                .entry(name)
                .and_modify(|previous| {
                    if previous.as_ref() != Some(&dir) {
                        *previous = None;
                    }
                })
                .or_insert(Some(dir));
        }
        for (name, plain) in external {
            if registry.len() > BINDING_LIMIT {
                break;
            }
            if plain && !names.contains_key(&name) {
                registry.push(RustCrateBinding {
                    consumer: consumer.to_string(),
                    name,
                    root: None,
                });
            }
        }
        for (name, dir) in names {
            if let Some(dir) = dir {
                if bindings.libraries.len() == BINDING_LIMIT {
                    return Ok(None);
                }
                bindings.libraries.push(RustCrateBinding {
                    consumer: consumer.to_string(),
                    name,
                    root: Some(format!("{dir}src/")),
                });
            }
        }
    }
    bindings.registry_limited = bindings.libraries.len() + registry.len() > BINDING_LIMIT;
    if !bindings.registry_limited {
        bindings.libraries.extend(registry);
    }
    Ok(Some(bindings))
}
