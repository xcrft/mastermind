mod launch;
mod routes;

use super::rust_crates::Binary;
use super::{ChangeImpactError, CliDispatch, ImpactedSymbol, SeedEvidence, Store, SymbolEvidence};
use crate::bounded_fs::{
    read_regular_file_with_capability, BoundedReadError, ReadControl, RootCapability,
};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use tree_sitter::{Node, ParseOptions, Parser, Tree};

pub(super) const LINK_LIMIT: usize = 2_048;
const FILE_LIMIT: usize = 128;
const BYTE_LIMIT: usize = 8 * 1024 * 1024;
const NODE_LIMIT: usize = 2_000_000;
const CACHE_BYTES: usize = 2 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    pub(super) static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Link {
    pub test: SymbolEvidence,
    pub dispatch: CliDispatch,
    pub seed: SeedEvidence,
    pub depth: u32,
}

#[derive(Default)]
pub(crate) struct Cache(RefCell<Option<Arc<Analysis>>>);

#[derive(Default)]
pub(super) struct Analysis {
    key: [u8; 32],
    files: Vec<String>,
    pub links: Vec<Link>,
}

impl Cache {
    pub(super) fn publish(&self, analysis: Arc<Analysis>) {
        if analysis.files.is_empty()
            || self
                .0
                .borrow()
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, &analysis))
        {
            return;
        }
        let mut bytes = analysis.files.capacity() * size_of::<String>()
            + analysis.files.iter().map(String::capacity).sum::<usize>()
            + analysis.links.capacity() * size_of::<Link>();
        for link in &analysis.links {
            let symbol_bytes =
                |s: &SymbolEvidence| s.file.capacity() + s.name.capacity() + s.kind.capacity();
            let seed = &link.seed;
            bytes += symbol_bytes(&link.test)
                + symbol_bytes(&link.dispatch.handler)
                + link.dispatch.binary.capacity()
                + link.dispatch.command.capacity()
                + seed.file.capacity()
                + seed.name.capacity()
                + seed.kind.capacity()
                + seed.change.capacity();
        }
        self.0.replace((bytes <= CACHE_BYTES).then_some(analysis));
    }
}

fn cache_key(
    store: &Store,
    root: &RootCapability,
    snapshot: &super::CheckedSnapshotToken,
    binaries: &[Binary],
    seeds: &[SeedEvidence],
    impacts: &[ImpactedSymbol],
) -> std::result::Result<[u8; 32], ChangeImpactError> {
    let mut digest = Sha256::new();
    let mut writer = crate::hex::Sha256Writer {
        hasher: &mut digest,
        inner: std::io::sink(),
    };
    let targets: Vec<_> = binaries
        .iter()
        .map(|bin| (&bin.dir, &bin.name, &bin.library))
        .collect();
    serde_json::to_writer(
        &mut writer,
        &(
            root.canonical_root().as_os_str().as_encoded_bytes(),
            snapshot.data_version,
            store.connection_changes(),
            &snapshot.structural_worktree_token,
            targets,
            seeds,
        ),
    )
    .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    for chunk in impacts.chunks(128) {
        if store.work_interrupted() {
            return Err(ChangeImpactError::GitTimeout);
        }
        serde_json::to_writer(&mut writer, chunk)
            .map_err(|_| ChangeImpactError::SnapshotChanged)?;
    }
    Ok(digest.finalize().into())
}

#[derive(Debug)]
enum Failure {
    Limit,
    Query(ChangeImpactError),
}

impl From<rusqlite::Error> for Failure {
    fn from(_: rusqlite::Error) -> Self {
        Self::Query(ChangeImpactError::IndexUnavailable)
    }
}

type Result<T> = std::result::Result<T, Failure>;

struct Source {
    text: String,
    tree: Tree,
}

impl Source {
    fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    fn text(&self, node: Node<'_>) -> &str {
        &self.text[node.byte_range()]
    }

    fn field(&self, node: Node<'_>, name: &str) -> &str {
        node.child_by_field_name(name).map_or("", |n| self.text(n))
    }
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|child| !child.is_extra())
        .collect::<Vec<_>>()
        .into_iter()
}

fn nodes<'a>(root: Node<'a>, kind: &'static str) -> impl Iterator<Item = Node<'a>> {
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        while let Some(node) = stack.pop() {
            if node.named_child_count() != 0 {
                stack.extend(children(node));
            }
            if node.kind() == kind {
                return Some(node);
            }
        }
        None
    })
}

struct Scan<'a> {
    store: &'a Store,
    root: &'a RootCapability,
    control: ReadControl<'a>,
    files: &'a mut Vec<String>,
    bytes_left: usize,
    nodes_left: usize,
    parser: Parser,
    modules: BTreeMap<String, Rc<Source>>,
}

impl Scan<'_> {
    fn module(&mut self, path: &str) -> Result<Option<Rc<Source>>> {
        if let Some(source) = self.modules.get(path) {
            return Ok(Some(Rc::clone(source)));
        }
        let source = self.source(path)?.map(Rc::new);
        if let Some(parsed) = &source {
            self.modules.insert(path.to_owned(), Rc::clone(parsed));
        }
        Ok(source)
    }

    fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(hash) = self.store.file_content_sha256(path)? else {
            return Ok(None);
        };
        if self.files.len() >= FILE_LIMIT {
            return Err(Failure::Limit);
        }
        let limit = crate::indexer::MAX_INDEXABLE_FILE_SIZE.min(self.bytes_left as u64);
        let file = read_regular_file_with_capability(
            self.root,
            Path::new(path),
            limit,
            limit,
            self.control,
        )
        .map_err(|error| match error {
            BoundedReadError::Interrupted | BoundedReadError::DeadlineExceeded => {
                Failure::Query(ChangeImpactError::GitTimeout)
            }
            BoundedReadError::TooLarge { .. } => Failure::Limit,
            _ => Failure::Query(ChangeImpactError::SnapshotChanged),
        })?;
        if crate::hex::sha256(&file.bytes) != hash {
            return Err(Failure::Query(ChangeImpactError::IndexStale));
        }
        self.files.push(path.to_owned());
        self.bytes_left -= file.bytes.len();
        Ok(Some(file.bytes))
    }

    fn source(&mut self, path: &str) -> Result<Option<Source>> {
        let Some(bytes) = self.read(path)? else {
            return Ok(None);
        };
        let Ok(text) = String::from_utf8(bytes) else {
            return Ok(None);
        };
        let mut check = |_: &tree_sitter::ParseState| {
            if self.control.check().is_err() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        #[cfg(test)]
        PARSES.set(PARSES.get() + 1);
        let tree = self
            .parser
            .parse_with_options(
                &mut |i, _| text.as_bytes().get(i..).unwrap_or_default(),
                None,
                Some(ParseOptions::new().progress_callback(&mut check)),
            )
            .ok_or(Failure::Query(ChangeImpactError::GitTimeout))?;
        self.nodes_left = self
            .nodes_left
            .checked_sub(tree.root_node().descendant_count())
            .ok_or(Failure::Limit)?;
        Ok(Some(Source { text, tree }))
    }
}

pub(super) fn links(
    store: &Store,
    root: &RootCapability,
    snapshot: &mut super::CheckedSnapshotToken,
    seeds: &[SeedEvidence],
    impacts: &[ImpactedSymbol],
) -> std::result::Result<Option<Arc<Analysis>>, ChangeImpactError> {
    let Some(bindings) = &snapshot.rust_crates else {
        return Ok(None);
    };
    let binaries = &bindings.binaries;
    if binaries.is_empty() {
        return Ok(Some(Arc::default()));
    }
    let key = cache_key(store, root, snapshot, binaries, seeds, impacts)?;
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| ChangeImpactError::IndexUnavailable)?;
    let scan = Scan {
        store,
        root,
        files: &mut snapshot.cli_files,
        parser,
        control: ReadControl {
            deadline: store.request_deadline(),
            interrupted: Some(&|| store.work_interrupted()),
        },
        modules: BTreeMap::new(),
        bytes_left: BYTE_LIMIT,
        nodes_left: NODE_LIMIT,
    };
    match scan.analyze(key, binaries, seeds, impacts) {
        Ok(analysis) => Ok(Some(analysis)),
        Err(Failure::Limit) => Ok(None),
        Err(Failure::Query(error)) => Err(error),
    }
}

impl Scan<'_> {
    fn analyze(
        mut self,
        key: [u8; 32],
        binaries: &[Binary],
        seeds: &[SeedEvidence],
        impacts: &[ImpactedSymbol],
    ) -> Result<Arc<Analysis>> {
        if let Some(cached) = self
            .store
            .rust_cli_cache
            .0
            .borrow()
            .as_ref()
            .filter(|entry| entry.key == key)
        {
            for path in &cached.files {
                if self.read(path)?.is_none() {
                    return Err(Failure::Query(ChangeImpactError::SnapshotChanged));
                }
            }
            return Ok(Arc::clone(cached));
        }
        let mut links = Vec::new();
        for bin in binaries {
            package_links(&mut self, bin, seeds, impacts, &mut links)?;
        }
        Ok(Arc::new(Analysis {
            key,
            files: self.files.clone(),
            links,
        }))
    }
}

fn package_links(
    scan: &mut Scan<'_>,
    bin: &Binary,
    seeds: &[SeedEvidence],
    impacts: &[ImpactedSymbol],
    links: &mut Vec<Link>,
) -> Result<()> {
    let routes = routes::affected(scan, bin, seeds, impacts)?;
    if routes.entries.is_empty() {
        return Ok(());
    }
    let prefix = format!("{}tests/", bin.dir);
    let remaining = FILE_LIMIT - scan.files.len();
    let (total, entries) =
        scan.store
            .files_under_bounded(Some(&prefix), Some("rust"), remaining)?;
    if total as usize > remaining {
        return Err(Failure::Limit);
    }
    for entry in entries {
        if entry.symbol_count > 4096 {
            return Err(Failure::Limit);
        }
        let Some(source) = scan.source(&entry.path)? else {
            continue;
        };
        if !source.text.contains("CARGO_BIN_EXE_") {
            continue;
        }
        let tests = scan
            .store
            .symbols_in_file(&entry.path)?
            .into_iter()
            .filter(|s| {
                super::test_attribute(s.decorators.as_deref().unwrap_or(""))
                    && super::test_symbol(s)
            })
            .map(|s| super::symbol_evidence(&s));
        launch::collect(&source, bin, &routes, tests, scan.control, links)?;
    }
    Ok(())
}

#[test]
fn impact_cache_releases_replaced_and_oversized_results() {
    let cache = Cache::default();
    let publish = |id, capacity| {
        let mut path = String::with_capacity(capacity);
        path.push_str("src/main.rs");
        let entry = Arc::new(Analysis {
            key: [id; 32],
            files: vec![path],
            links: vec![],
        });
        let handle = Arc::downgrade(&entry);
        cache.publish(entry);
        handle
    };
    let first = publish(1, 16);
    assert!(first.upgrade().is_some());
    let second = publish(2, 16);
    assert!(first.upgrade().is_none());
    assert!(second.upgrade().is_some());
    assert!(publish(3, CACHE_BYTES + 1).upgrade().is_none());
}
