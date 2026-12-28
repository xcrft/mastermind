mod launch;
mod routes;

use super::rust_crates::Binary;
use super::{ChangeImpactError, CliDispatch, ImpactedSymbol, SeedEvidence, Store, SymbolEvidence};
use crate::bounded_fs::{
    read_regular_file_with_capability, BoundedReadError, ReadControl, RootCapability,
};
use std::collections::BTreeMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::rc::Rc;
use tree_sitter::{Node, ParseOptions, Parser, Tree};

pub(super) const LINK_LIMIT: usize = 2_048;
const FILE_LIMIT: usize = 128;
const BYTE_LIMIT: usize = 8 * 1024 * 1024;
const NODE_LIMIT: usize = 2_000_000;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Link {
    pub test: SymbolEvidence,
    pub dispatch: CliDispatch,
    pub seed: SeedEvidence,
    pub depth: u32,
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

    fn source(&mut self, path: &str) -> Result<Option<Source>> {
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
        let Ok(text) = String::from_utf8(file.bytes) else {
            return Ok(None);
        };
        let mut check = |_: &tree_sitter::ParseState| {
            if self.control.check().is_err() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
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
    binaries: &[Binary],
    seeds: &[SeedEvidence],
    impacts: &[ImpactedSymbol],
    files: &mut Vec<String>,
) -> std::result::Result<Option<Vec<Link>>, ChangeImpactError> {
    if binaries.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| ChangeImpactError::IndexUnavailable)?;
    let mut scan = Scan {
        store,
        root,
        files,
        parser,
        control: ReadControl {
            deadline: store.request_deadline(),
            interrupted: Some(&|| store.work_interrupted()),
        },
        modules: BTreeMap::new(),
        bytes_left: BYTE_LIMIT,
        nodes_left: NODE_LIMIT,
    };
    let mut links = Vec::new();
    for bin in binaries {
        match package_links(&mut scan, bin, seeds, impacts, &mut links) {
            Ok(()) => (),
            Err(Failure::Limit) => return Ok(None),
            Err(Failure::Query(error)) => return Err(error),
        }
    }
    Ok(Some(links))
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
