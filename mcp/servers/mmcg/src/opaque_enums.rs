//! One row for a C/C++ enum that one file declares opaque and another file
//! defines.
//!
//! The extractor keeps the `;` in the signature of an opaque enum, such as
//! `enum class Tone : int;`, so a row tells an opaque enum from a definition.
//! When another indexed file defines an enum with the same qualified name,
//! the opaque row is left out of its file. [`SHADOWED_META_KEY`] names each
//! left-out enum by file, so the row comes back once no other file defines
//! it. A file that still breaks this rule after a write is parsed again.

use crate::store::{
    meta_value_on, set_meta_on, PendingConceptCorpus, PendingEdge, PendingFile, PendingSymbol,
    Store,
};
use rusqlite::{Connection, Result as SqlResult};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(crate) const SHADOWED_META_KEY: &str = "cpp_shadowed_opaque_enums";
const LANGUAGE: &str = "cpp";
/// The file row every symbol of a file hangs under. It is not a scope.
const MODULE: &str = "<module>";

type Shadowed = BTreeMap<String, BTreeSet<String>>;

pub(crate) fn is_opaque(kind: &str, signature: Option<&str>) -> bool {
    kind == "enum" && signature.is_some_and(|text| text.trim_end().ends_with(';'))
}

/// `symbols[index]` qualified by its parents, as `paint::Brush::Tip`. The
/// store keys its rows the same way in `Store::cpp_enum_rows`.
pub(crate) fn pending_key(symbols: &[PendingSymbol], index: usize) -> String {
    let mut parts = vec![symbols[index].name.as_str()];
    let mut current = symbols[index].parent_index;
    let mut steps = 0;
    while let Some(parent) = current {
        if parent >= symbols.len() || steps > symbols.len() {
            break;
        }
        if symbols[parent].name != MODULE {
            parts.push(symbols[parent].name.as_str());
        }
        current = symbols[parent].parent_index;
        steps += 1;
    }
    parts.reverse();
    parts.join("::")
}

/// The files that define each enum key.
fn definitions(store: &Store) -> SqlResult<HashMap<String, BTreeSet<String>>> {
    let mut defined: HashMap<String, BTreeSet<String>> = HashMap::new();
    for row in store.cpp_enum_rows()? {
        if !is_opaque("enum", row.signature.as_deref()) {
            defined.entry(row.key).or_default().insert(row.file_path);
        }
    }
    Ok(defined)
}

fn defined_elsewhere(defined: &HashMap<String, BTreeSet<String>>, key: &str, file: &str) -> bool {
    defined
        .get(key)
        .is_some_and(|files| files.iter().any(|other| other != file))
}

fn shadowed(store: &Store) -> SqlResult<Shadowed> {
    Ok(store
        .meta_value(SHADOWED_META_KEY)?
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}

fn write_shadowed(store: &Store, shadowed: &Shadowed) -> SqlResult<()> {
    let value = serde_json::to_string(shadowed).unwrap_or_else(|_| "{}".to_string());
    store.set_meta(SHADOWED_META_KEY, &value)
}

/// Leaves out of `pending` each opaque enum that another indexed file
/// defines, and returns their keys for [`record`].
pub(crate) fn leave_out_defined_elsewhere(
    store: &Store,
    pending: &mut PendingFile,
    documentation: &mut PendingConceptCorpus,
) -> SqlResult<BTreeSet<String>> {
    if pending.language != LANGUAGE {
        return Ok(BTreeSet::new());
    }
    let opaque: Vec<usize> = (0..pending.symbols.len())
        .filter(|&index| {
            let symbol = &pending.symbols[index];
            is_opaque(&symbol.kind, symbol.signature.as_deref())
        })
        .collect();
    if opaque.is_empty() {
        return Ok(BTreeSet::new());
    }
    let defined = definitions(store)?;
    let mut keys = BTreeSet::new();
    let mut left_out = HashSet::new();
    for index in opaque {
        let key = pending_key(&pending.symbols, index);
        if defined_elsewhere(&defined, &key, &pending.path) {
            left_out.insert(index);
            keys.insert(key);
        }
    }
    remove_symbols(
        &mut pending.symbols,
        &mut pending.edges,
        &mut documentation.documents,
        &left_out,
    );
    Ok(keys)
}

/// Opaque enums of `path` that `store` already left out, for a parse of
/// another version of the same file.
pub(crate) fn left_out_keys(store: &Store, path: &str) -> SqlResult<BTreeSet<String>> {
    Ok(shadowed(store)?.remove(path).unwrap_or_default())
}

/// Removes the symbols at `left_out` and renumbers what points at the rest.
pub(crate) fn remove_symbols(
    symbols: &mut Vec<PendingSymbol>,
    edges: &mut Vec<PendingEdge>,
    documents: &mut Vec<crate::store::PendingConceptDocumentation>,
    left_out: &HashSet<usize>,
) {
    if left_out.is_empty() {
        return;
    }
    let mut renumbered = Vec::with_capacity(symbols.len());
    let mut next = 0;
    for index in 0..symbols.len() {
        if left_out.contains(&index) {
            renumbered.push(None);
        } else {
            renumbered.push(Some(next));
            next += 1;
        }
    }
    let mut index = 0;
    symbols.retain(|_| {
        let keep = !left_out.contains(&index);
        index += 1;
        keep
    });
    for symbol in symbols.iter_mut() {
        symbol.parent_index = symbol
            .parent_index
            .and_then(|parent| renumbered.get(parent).copied().flatten());
    }
    edges.retain(|edge| renumbered.get(edge.from_index).copied().flatten().is_some());
    for edge in edges.iter_mut() {
        edge.from_index = renumbered[edge.from_index].unwrap();
    }
    documents.retain(|document| {
        renumbered
            .get(document.symbol_index)
            .copied()
            .flatten()
            .is_some()
    });
    for document in documents.iter_mut() {
        document.symbol_index = renumbered[document.symbol_index].unwrap();
    }
}

/// Records which opaque enums of `path` were left out after its commit.
fn record_on(connection: &Connection, path: &str, keys: &BTreeSet<String>) -> SqlResult<()> {
    let mut all: Shadowed = meta_value_on(connection, SHADOWED_META_KEY)?
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default();
    let changed = if keys.is_empty() {
        all.remove(path).is_some()
    } else {
        all.insert(path.to_string(), keys.clone()).as_ref() != Some(keys)
    };
    if changed {
        let value = serde_json::to_string(&all).unwrap_or_else(|_| "{}".to_string());
        set_meta_on(connection, SHADOWED_META_KEY, &value)?;
    }
    Ok(())
}

/// Commits `pending` and records `keys`, the enums [`leave_out_defined_elsewhere`]
/// left out of it, in one transaction. A file is never written with keys that
/// do not match its rows.
pub(crate) fn commit_recording(
    store: &mut Store,
    pending: PendingFile,
    documentation: PendingConceptCorpus,
    keys: BTreeSet<String>,
) -> SqlResult<()> {
    let path = pending.path.clone();
    store.commit_file_with_concepts_and(pending, documentation, |connection| {
        record_on(connection, &path, &keys)
    })
}

/// Indexed files whose rows break the rule now: an opaque row that another
/// file defines, or a left-out enum that no other file defines any more.
/// Entries for files that left the index are dropped.
pub(crate) fn files_to_reindex(store: &Store) -> SqlResult<BTreeSet<String>> {
    let defined = definitions(store)?;
    let mut files = BTreeSet::new();
    for row in store.cpp_enum_rows()? {
        if is_opaque("enum", row.signature.as_deref())
            && defined_elsewhere(&defined, &row.key, &row.file_path)
        {
            files.insert(row.file_path);
        }
    }
    let mut all = shadowed(store)?;
    if all.is_empty() {
        return Ok(files);
    }
    let indexed: HashSet<String> = store.indexed_paths()?.into_iter().collect();
    let before = all.len();
    all.retain(|file, _| indexed.contains(file));
    if all.len() != before {
        write_shadowed(store, &all)?;
    }
    for (file, keys) in &all {
        if keys
            .iter()
            .any(|key| !defined_elsewhere(&defined, key, file))
        {
            files.insert(file.clone());
        }
    }
    Ok(files)
}
