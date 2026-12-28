use super::{
    children, nodes, Binary, CliDispatch, Failure, ImpactedSymbol, Result, Scan, SeedEvidence,
    Source, SymbolEvidence,
};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

#[derive(Default)]
pub(super) struct Routes {
    globals: BTreeMap<String, bool>,
    pub entries: Vec<Route>,
}

pub(super) struct Route {
    pub dispatch: CliDispatch,
    pub seed: SeedEvidence,
    pub depth: u32,
    flags: Vec<(String, bool)>,
}

impl Routes {
    pub fn matching<'a>(&'a self, mut args: &'a [&str]) -> impl Iterator<Item = &'a Route> {
        while let Some((arg, rest)) = args.split_first() {
            let Some(takes_value) = self.globals.get(*arg) else {
                break;
            };
            args = rest.get(usize::from(*takes_value)..).unwrap_or_default();
        }
        self.entries.iter().filter(move |route| {
            let mut tail = args.iter().copied();
            route
                .dispatch
                .command
                .split(' ')
                .all(|name| tail.next() == Some(name))
                && route.flags.iter().all(|(flag, required)| {
                    tail.clone()
                        .take_while(|arg| *arg != "--")
                        .any(|arg| arg == flag)
                        == *required
                })
        })
    }
}

fn kebab(name: &str) -> String {
    let mut result = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() && prev_lower {
            result.push('-');
        }
        result.push(if c == '_' {
            '-'
        } else {
            c.to_ascii_lowercase()
        });
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
    }
    result
}

fn attributes(source: &Source, node: Node<'_>) -> String {
    std::iter::successors(node.prev_named_sibling(), |n| n.prev_named_sibling())
        .take_while(|n| n.kind() == "attribute_item" || n.is_extra())
        .filter(|n| n.kind() == "attribute_item")
        .map(|n| source.text(n))
        .flat_map(str::split_whitespace)
        .collect()
}

struct Variant {
    word: String,
    subcommand: bool,
}

fn command(
    source: &Source,
    pattern: Node<'_>,
    root: &str,
    variants: &BTreeMap<String, Variant>,
) -> Option<String> {
    if pattern.child_by_field_name("condition").is_some() {
        return None;
    }
    let mut pattern = pattern.named_child(0)?;
    let mut words = Vec::new();
    loop {
        let path = pattern.child_by_field_name("type").unwrap_or(pattern);
        let name = source.text(path);
        if words.is_empty() && name.split_once("::")?.0 != root {
            return None;
        }
        let variant = variants.get(name)?;
        words.push(variant.word.as_str());
        if !variant.subcommand {
            break;
        }
        pattern = pattern.named_child(1)?;
    }
    Some(words.join(" "))
}

#[derive(Clone)]
struct Target<'a> {
    symbol: SymbolEvidence,
    depth: u32,
    seeds: &'a [SeedEvidence],
}

fn module<'a>(bin: &Binary, path: &'a str) -> Option<&'a str> {
    let source = path.strip_prefix(&bin.dir)?.strip_prefix("src/")?;
    match source {
        "main.rs" => Some("<binary>"),
        "lib.rs" => Some(""),
        _ => source
            .strip_suffix("/mod.rs")
            .or_else(|| source.strip_suffix(".rs")),
    }
}

fn qualify(module: &str, name: &str) -> String {
    if module.is_empty() {
        name.to_owned()
    } else {
        format!("{}::{name}", module.replace('/', "::"))
    }
}

fn resolve(bin: &Binary, caller: &str, call: &str) -> String {
    if let Some((prefix, path)) = call.split_once("::") {
        if Some(prefix) == bin.library.as_deref() {
            return path.to_owned();
        }
        if prefix == "crate" {
            return if caller.ends_with("src/main.rs") && !path.contains("::") {
                qualify("<binary>", path)
            } else {
                path.to_owned()
            };
        }
        return call.to_owned();
    }
    qualify(module(bin, caller).unwrap_or_default(), call)
}

type Targets<'a> = BTreeMap<String, Target<'a>>;

fn targets<'a>(
    scan: &Scan<'_>,
    bin: &Binary,
    main: &str,
    seeds: &'a [SeedEvidence],
    impacts: &'a [ImpactedSymbol],
) -> Result<Targets<'a>> {
    let mut targets = Targets::new();
    let mut ambiguous = BTreeSet::new();
    let mut methods = BTreeMap::new();
    let mut register = |key: String, item: Target<'a>| {
        if let Some(prev) = targets.get(&key) {
            if prev.symbol != item.symbol {
                ambiguous.insert(key);
            }
        } else {
            targets.insert(key, item);
        }
    };
    let mut add = |item: Target<'a>| {
        let Some(path) = module(bin, &item.symbol.file) else {
            return;
        };
        match item.symbol.kind.as_str() {
            "function" => register(qualify(path, &item.symbol.name), item),
            "method" => {
                methods.entry(item.symbol.clone()).or_insert(item);
            }
            _ => (),
        }
    };
    for seed in seeds.iter().filter(|s| s.change != "removed") {
        let symbol = SymbolEvidence {
            file: seed.file.clone(),
            name: seed.name.clone(),
            line: seed.line,
            kind: seed.kind.clone(),
        };
        add(Target {
            symbol,
            depth: 0,
            seeds: std::slice::from_ref(seed),
        });
    }
    for hit in impacts {
        add(Target {
            symbol: hit.symbol.clone(),
            depth: hit.minimum_depth,
            seeds: &hit.seeds,
        });
    }
    if let Some(library) = bin.library.as_deref().filter(|_| !methods.is_empty()) {
        let calls = scan
            .store
            .rust_imported_method_calls(main, library, super::LINK_LIMIT + 1)?;
        if calls.len() > super::LINK_LIMIT {
            return Err(Failure::Limit);
        }
        for (path, method) in calls {
            if let Some(target) = methods.get(&super::super::symbol_evidence(&method)) {
                register(path, target.clone());
            }
        }
    }
    targets.retain(|name, _| !ambiguous.contains(name));
    Ok(targets)
}

fn aliases(
    scan: &mut Scan<'_>,
    bin: &Binary,
    targets: &Targets<'_>,
) -> Result<BTreeMap<String, String>> {
    let mut result = BTreeMap::new();
    let modules: BTreeSet<_> = targets
        .keys()
        .filter_map(|path| {
            let (dir, subpath) = path.split_once("::")?;
            subpath.contains("::").then_some(dir)
        })
        .collect();
    for dir in modules {
        let Some(source) = scan.module(&format!("{}src/{dir}/mod.rs", bin.dir))? else {
            continue;
        };
        for import in children(source.root()).filter(|n| n.kind() == "use_declaration") {
            let Some(alias) = import
                .child_by_field_name("argument")
                .filter(|n| n.kind() == "use_as_clause")
            else {
                continue;
            };
            let key = qualify(dir, source.field(alias, "alias"));
            let value = qualify(
                dir,
                source.field(alias, "path").trim_start_matches("self::"),
            );
            result
                .entry(key)
                .and_modify(|name: &mut String| name.clear())
                .or_insert(value);
        }
    }
    Ok(result)
}

fn flag_guard(source: &Source, call: Node<'_>, bools: &BTreeSet<&str>) -> Vec<(String, bool)> {
    let mut child = call;
    while let Some(parent) = child.parent() {
        if parent.kind() == "function_item" {
            break;
        }
        if parent.kind() == "if_expression"
            && parent.child_by_field_name("consequence") == Some(child)
        {
            let condition = source.field(parent, "condition");
            if condition.contains("||") {
                break;
            }
            return condition
                .split("&&")
                .filter_map(|term| {
                    let term = term.trim();
                    let (base, field) = term.trim_start_matches('!').split_once('.')?;
                    (base.chars().all(|c| c.is_alphanumeric() || c == '_') && bools.contains(field))
                        .then(|| (format!("--{}", kebab(field)), !term.starts_with('!')))
                })
                .collect();
        }
        child = parent;
    }
    Vec::new()
}

fn required_flags<'a>(
    scan: &mut Scan<'_>,
    bin: &Binary,
    targets: &'a Targets<'a>,
    mut target: &'a Target<'a>,
    seed: &SeedEvidence,
    bools: &BTreeSet<&str>,
) -> Result<Vec<(String, bool)>> {
    if bools.is_empty() {
        return Ok(Vec::new());
    }
    while target.depth > 0 {
        let Some(source) = scan.module(&target.symbol.file)? else {
            break;
        };
        let Some(body) = nodes(source.root(), "function_item").find(|n| {
            n.start_position().row + 1 == target.symbol.line as usize
                && source.field(*n, "name") == target.symbol.name
        }) else {
            break;
        };
        let mut next = nodes(body, "call_expression").filter_map(|call| {
            let name = resolve(bin, &target.symbol.file, source.field(call, "function"));
            let child = targets.get(&name)?;
            (child.depth < target.depth && child.seeds.contains(seed)).then_some((call, child))
        });
        let Some((call, child)) = next.next() else {
            break;
        };
        if next.next().is_some() {
            break;
        }
        let flags = flag_guard(&source, call, bools);
        if !flags.is_empty() {
            return Ok(flags);
        }
        target = child;
    }
    Ok(Vec::new())
}

fn direct_method_call(source: &Source, call: Node<'_>, arm: Node<'_>) -> bool {
    let Some((owner, _)) = source.field(call, "function").split_once("::") else {
        return false;
    };
    let mut in_arm = true;
    for parent in std::iter::successors(call.parent(), |n| n.parent()) {
        if parent == arm {
            in_arm = false;
        }
        match parent.kind() {
            "block" => {
                if children(parent).any(|n| match n.kind() {
                    "use_declaration" => {
                        nodes(n, "use_wildcard").next().is_some()
                            || nodes(n, "identifier").any(|id| source.text(id) == owner)
                    }
                    "type_item" | "struct_item" | "enum_item" | "mod_item" => {
                        source.field(n, "name") == owner
                    }
                    _ => false,
                }) {
                    return false;
                }
            }
            "try_expression" | "let_declaration" | "expression_statement" => (),
            _ if in_arm => return false,
            "function_item" => break,
            _ => (),
        }
    }
    !in_arm
}

pub(super) fn affected(
    scan: &mut Scan<'_>,
    bin: &Binary,
    seeds: &[SeedEvidence],
    impacts: &[ImpactedSymbol],
) -> Result<Routes> {
    let mut routes = Routes::default();
    let main = format!("{}src/main.rs", bin.dir);
    let targets = targets(scan, bin, &main, seeds, impacts)?;
    if targets.is_empty() {
        return Ok(routes);
    }
    let Some(source) = scan.module(&main)? else {
        return Ok(routes);
    };
    let mut selectors = BTreeMap::new();
    let mut variants = BTreeMap::new();
    let mut flags = BTreeSet::new();
    for item in children(source.root()) {
        match item.kind() {
            "struct_item" => {
                let parser = attributes(&source, item).contains("Parser");
                for field in nodes(item, "field_declaration") {
                    let name = source.field(field, "name");
                    let ty = source.field(field, "type");
                    let attrs = attributes(&source, field);
                    if parser && attrs.contains("subcommand") {
                        selectors.insert(name, ty);
                    } else if parser && attrs.contains("global=true") && attrs.contains("long") {
                        routes
                            .globals
                            .insert(format!("--{}", kebab(name)), ty != "bool");
                    } else if ty == "bool" && attrs.contains("long") {
                        flags.insert(name);
                    }
                }
            }
            "enum_item" if attributes(&source, item).contains("Subcommand") => {
                let parent = source.field(item, "name");
                for v in nodes(item, "enum_variant") {
                    let name = source.field(v, "name");
                    let attrs = attributes(&source, v);
                    if !attrs.contains("name=") {
                        variants.insert(
                            qualify(parent, name),
                            Variant {
                                word: kebab(name),
                                subcommand: attrs.contains("subcommand"),
                            },
                        );
                    }
                }
            }
            _ => (),
        }
    }
    if selectors.is_empty() {
        return Ok(routes);
    }
    let aliases = aliases(scan, bin, &targets)?;
    for switch in nodes(source.root(), "match_expression") {
        let Some(value) = switch
            .child_by_field_name("value")
            .filter(|v| v.kind() == "field_expression")
        else {
            continue;
        };
        let Some(selector) = selectors.get(source.field(value, "field")) else {
            continue;
        };
        let Some(body) = switch.child_by_field_name("body") else {
            continue;
        };
        for arm in children(body).filter(|n| n.kind() == "match_arm") {
            let (Some(pattern), Some(value)) = (
                arm.child_by_field_name("pattern"),
                arm.child_by_field_name("value"),
            ) else {
                continue;
            };
            let Some(command) = command(&source, pattern, selector, &variants) else {
                continue;
            };
            for call in nodes(value, "call_expression") {
                let name = resolve(bin, &main, source.field(call, "function"));
                let Some(handler) = targets.get(aliases.get(&name).unwrap_or(&name)) else {
                    continue;
                };
                if handler.symbol.kind == "method"
                    && (source.field(call, "function") != name
                        || !direct_method_call(&source, call, arm))
                {
                    continue;
                }
                let bools = nodes(call, "shorthand_field_initializer")
                    .map(|n| source.text(n))
                    .filter(|n| flags.contains(n))
                    .collect();
                for seed in handler.seeds {
                    if routes.entries.len() >= 256
                        || command.len() > 1024
                        || handler.symbol.name.len() > 1024
                        || seed.name.len() > 1024
                    {
                        return Err(Failure::Limit);
                    }
                    let flags = required_flags(scan, bin, &targets, handler, seed, &bools)?;
                    routes.entries.push(Route {
                        dispatch: CliDispatch {
                            binary: bin.name.clone(),
                            command: command.clone(),
                            handler: handler.symbol.clone(),
                        },
                        depth: handler.depth + 1,
                        seed: seed.clone(),
                        flags,
                    });
                }
            }
        }
    }
    Ok(routes)
}
