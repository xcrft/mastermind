use super::routes::Routes;
use super::{
    children, nodes, Binary, ChangeImpactError, Failure, Link, ReadControl, Result, Source,
    SymbolEvidence, LINK_LIMIT,
};
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::Node;

const ARG_LIMIT: usize = 64;
const LAUNCH_METHODS: [&str; 3] = ["spawn", "status", "output"];
const STEP_LIMIT: usize = 2_000_000;

#[derive(Clone, Default)]
enum Value<'a> {
    #[default]
    Unknown,
    Binary,
    Callback(Node<'a>),
    Literal(&'a str),
    Args(Vec<&'a str>),
    Command(Vec<&'a str>),
}

impl<'a> Value<'a> {
    fn word(&self) -> &'a str {
        match self {
            Self::Literal(word) => word,
            _ => "",
        }
    }
}

type Locals<'a> = BTreeMap<&'a str, Value<'a>>;

struct Calls<'a> {
    source: &'a Source,
    binary_env: String,
    imported: bool,
    helpers: BTreeMap<&'a str, Node<'a>>,
    stack: Vec<Node<'a>>,
    control: ReadControl<'a>,
    steps: usize,
    launches: BTreeSet<Vec<&'a str>>,
}

fn builder_binding(mut node: Node<'_>) -> Option<Node<'_>> {
    while node.kind() == "call_expression" {
        node = node
            .child_by_field_name("function")?
            .child_by_field_name("value")?;
    }
    (node.kind() == "identifier").then_some(node)
}

fn command_import(source: &Source) -> bool {
    children(source.root()).any(|n| {
        if n.kind() != "use_declaration" {
            return false;
        }
        let path = source.field(n, "argument");
        path == "std::process::Command"
            || path
                .strip_prefix("std::process::{")
                .and_then(|s| s.strip_suffix('}'))
                .is_some_and(|group| group.split(',').any(|name| name.trim() == "Command"))
    })
}

pub(super) fn collect<'a>(
    source: &'a Source,
    bin: &Binary,
    routes: &Routes,
    tests: impl Iterator<Item = SymbolEvidence>,
    control: ReadControl<'a>,
    links: &mut Vec<Link>,
) -> Result<()> {
    let mut helpers = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    let mut functions = BTreeMap::new();
    for function in nodes(source.root(), "function_item") {
        let name = source.field(function, "name");
        functions.insert((function.start_position().row as u32 + 1, name), function);
        if helpers.insert(name, function).is_some() {
            duplicates.insert(name);
        }
    }
    helpers.retain(|name, _| !duplicates.contains(name));
    let mut calls = Calls {
        source,
        binary_env: format!("env!(\"CARGO_BIN_EXE_{}\")", bin.name),
        imported: command_import(source),
        helpers,
        stack: Vec::new(),
        control,
        steps: 0,
        launches: BTreeSet::new(),
    };
    for test in tests {
        let Some(function) = functions.get(&(test.line, test.name.as_str())) else {
            continue;
        };
        calls.invoke(*function, Vec::new(), 0)?;
        let mut matched = BTreeSet::new();
        for argv in &calls.launches {
            for route in routes.matching(argv) {
                if links.len() + matched.len() >= LINK_LIMIT || test.name.len() > 1024 {
                    return Err(Failure::Limit);
                }
                matched.insert(Link {
                    test: test.clone(),
                    dispatch: route.dispatch.clone(),
                    seed: route.seed.clone(),
                    depth: route.depth,
                });
            }
        }
        links.extend(matched);
        calls.launches.clear();
    }
    Ok(())
}

impl<'a> Calls<'a> {
    fn invoke(
        &mut self,
        function: Node<'a>,
        args: Vec<Value<'a>>,
        depth: usize,
    ) -> Result<Value<'a>> {
        if self.stack.contains(&function) {
            return Ok(Value::Unknown);
        }
        if self.stack.len() >= 12 {
            return Err(Failure::Limit);
        }
        let mut vars = Locals::new();
        if let Some(params) = function.child_by_field_name("parameters") {
            for (p, v) in children(params)
                .filter(|n| n.kind() != "self_parameter")
                .zip(args)
            {
                let pattern = p.child_by_field_name("pattern").unwrap_or(p);
                vars.insert(self.source.text(pattern), v);
            }
        }
        self.stack.push(function);
        let value = match function.child_by_field_name("body") {
            Some(body) => self.eval(body, &mut vars, depth)?,
            None => Value::Unknown,
        };
        self.stack.pop();
        Ok(value)
    }

    fn helper(&self, path: &str, name: &str, method: bool) -> Option<Node<'a>> {
        let function = *self.helpers.get(name)?;
        let params = function.child_by_field_name("parameters")?;
        let instance = children(params).any(|p| p.kind() == "self_parameter");
        if instance != method {
            return None;
        }
        if !method {
            let owner = function
                .parent()
                .and_then(|n| n.parent())
                .filter(|n| n.kind() == "impl_item");
            let matches = match (path.rsplit_once("::"), owner) {
                (Some((ty, _)), Some(item)) => {
                    ty == "Self" || ty == self.source.field(item, "type")
                }
                (None, None) => true,
                _ => false,
            };
            if !matches {
                return None;
            }
        }
        Some(function)
    }

    fn launch(&mut self, argv: Vec<&'a str>) -> Result<()> {
        if self.launches.len() >= LINK_LIMIT {
            return Err(Failure::Limit);
        }
        self.launches.insert(argv);
        Ok(())
    }

    fn assertion(&mut self, tokens: Node<'a>, vars: &mut Locals<'a>, depth: usize) -> Result<()> {
        let mut cursor = tokens.walk();
        let mut parts = tokens
            .children(&mut cursor)
            .skip(1)
            .filter(|n| !n.is_extra())
            .peekable();
        parts.next_if(|n| n.kind() == "!");
        let Some(first) = parts.next().filter(|n| n.kind() == "identifier") else {
            return Ok(());
        };
        let method = parts.next_if(|n| n.kind() == ".").is_some();
        let callee = if method { parts.next() } else { Some(first) };
        let (Some(name), Some(args)) = (callee, parts.next()) else {
            return Ok(());
        };
        if name.kind() != "identifier"
            || args.kind() != "token_tree"
            || !self.source.text(args).starts_with('(')
        {
            return Ok(());
        }
        let name = self.source.text(name);
        if !method && vars.contains_key(name) {
            return Ok(());
        }
        let Some(helper) = self.helper(name, name, method) else {
            return Ok(());
        };
        let values = if method && self.source.text(args) == "()" {
            Vec::new()
        } else {
            let (Some(reference), Some(array), Some(end)) =
                (args.child(1), args.child(2), args.child(3))
            else {
                return Ok(());
            };
            if reference.kind() != "&"
                || array.kind() != "token_tree"
                || !self.source.text(array).starts_with('[')
                || !matches!(end.kind(), "," | ")")
            {
                return Ok(());
            }
            vec![self.words(array, vars, depth)?]
        };
        if let Value::Command(argv) = self.invoke(helper, values, depth)? {
            if let (Some(dot), Some(call), Some(params)) =
                (parts.next(), parts.next(), parts.next())
            {
                if dot.kind() == "."
                    && LAUNCH_METHODS.contains(&self.source.text(call))
                    && self.source.text(params) == "()"
                {
                    self.launch(argv)?;
                }
            }
        }
        Ok(())
    }

    fn words(&mut self, node: Node<'a>, vars: &mut Locals<'a>, depth: usize) -> Result<Value<'a>> {
        let mut words = Vec::new();
        for child in children(node) {
            if node.kind() == "token_tree"
                && (!matches!(child.kind(), "string_literal" | "identifier")
                    || !child
                        .prev_sibling()
                        .is_some_and(|p| matches!(p.kind(), "[" | ",")))
            {
                return Ok(Value::Unknown);
            }
            let word = self.eval(child, vars, depth)?.word();
            if words.len() < ARG_LIMIT + 1 {
                words.push(word);
            }
        }
        Ok(Value::Args(words))
    }

    fn block(&mut self, node: Node<'a>, vars: &mut Locals<'a>, depth: usize) -> Result<Value<'a>> {
        let mut bindings = Vec::new();
        let mut value = Value::Unknown;
        for child in children(node) {
            if child.kind() == "let_declaration" {
                let name = self.source.field(child, "pattern");
                let init = match child.child_by_field_name("value") {
                    Some(expr) => self.eval(expr, vars, depth)?,
                    None => Value::Unknown,
                };
                bindings.push((name, vars.insert(name, init)));
                value = Value::Unknown;
            } else {
                value = self.eval(child, vars, depth)?;
                if child.kind() == "return_expression"
                    || (child.kind() == "expression_statement"
                        && child
                            .named_child(0)
                            .is_some_and(|expr| expr.kind() == "return_expression"))
                {
                    break;
                }
            }
        }
        for (name, previous) in bindings.into_iter().rev() {
            if let Some(previous) = previous {
                vars.insert(name, previous);
            } else {
                vars.remove(name);
            }
        }
        Ok(value)
    }

    fn eval(&mut self, node: Node<'a>, vars: &mut Locals<'a>, depth: usize) -> Result<Value<'a>> {
        self.steps += 1;
        if depth > 80 || self.steps > STEP_LIMIT {
            return Err(Failure::Limit);
        }
        if self.steps.is_multiple_of(512) && self.control.check().is_err() {
            return Err(Failure::Query(ChangeImpactError::GitTimeout));
        }
        let src = self.source;
        let depth = depth + 1;
        match node.kind() {
            "identifier" => return Ok(vars.get(src.text(node)).cloned().unwrap_or_default()),
            "string_literal" => {
                let text = src.text(node);
                if let Some(word) = text.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                    return Ok(Value::Literal(word));
                }
            }
            "macro_invocation" => {
                if src.text(node) == self.binary_env {
                    return Ok(Value::Binary);
                }
                if let Some(tokens) = children(node).find(|n| n.kind() == "token_tree") {
                    match src.field(node, "macro") {
                        "vec" if src.text(tokens).starts_with('[') => {
                            return self.words(tokens, vars, depth);
                        }
                        "assert" => self.assertion(tokens, vars, depth)?,
                        _ => (),
                    }
                }
            }
            "closure_expression" => return Ok(Value::Callback(node)),
            "function_item" | "attribute_item" => (),
            "block" => return self.block(node, vars, depth),
            "expression_statement" | "parenthesized_expression" | "return_expression" => {
                if let Some(expr) = children(node).next() {
                    return self.eval(expr, vars, depth);
                }
            }
            "reference_expression" => {
                if let Some(value) = node.child_by_field_name("value") {
                    return self.eval(value, vars, depth);
                }
            }
            "assignment_expression" => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) {
                    let result = self.eval(right, vars, depth)?;
                    if left.kind() == "identifier" {
                        vars.insert(src.text(left), result);
                    } else if left.kind() == "index_expression" {
                        if let Some(array) = left.named_child(0) {
                            vars.insert(src.text(array), Value::Unknown);
                        }
                    }
                }
            }
            "array_expression" => return self.words(node, vars, depth),
            "call_expression" => {
                if let (Some(func), Some(params)) = (
                    node.child_by_field_name("function"),
                    node.child_by_field_name("arguments"),
                ) {
                    return self.call(func, params, vars, depth);
                }
            }
            _ => {
                for child in children(node) {
                    self.eval(child, vars, depth)?;
                }
            }
        }
        Ok(Value::Unknown)
    }

    fn call(
        &mut self,
        func: Node<'a>,
        params: Node<'a>,
        vars: &mut Locals<'a>,
        depth: usize,
    ) -> Result<Value<'a>> {
        let src = self.source;
        let receiver = func.child_by_field_name("value");
        let mut base = Value::Unknown;
        if let Some(obj) = receiver {
            base = self.eval(obj, vars, depth)?;
        }
        let mut args = Vec::new();
        for arg in children(params) {
            let value = self.eval(arg, vars, depth)?;
            if args.len() == ARG_LIMIT {
                return Err(Failure::Limit);
            }
            args.push(value);
        }
        let path = src.text(func);
        if path == "std::process::Command::new" || (self.imported && path == "Command::new") {
            return Ok(if matches!(args.as_slice(), [Value::Binary]) {
                Value::Command(Vec::new())
            } else {
                Value::Unknown
            });
        }
        let name = if receiver.is_some() {
            src.field(func, "field")
        } else {
            path.rsplit("::").next().unwrap_or(path)
        };
        if let Value::Command(mut argv) = base {
            if LAUNCH_METHODS.contains(&name) && args.is_empty() {
                self.launch(argv)?;
                return Ok(Value::Unknown);
            }
            match name {
                "arg" => argv.push(args.first().map_or("", Value::word)),
                "args" => match args.first() {
                    Some(Value::Args(words)) => argv.extend(words),
                    _ => argv.push(""),
                },
                "current_dir" | "env" | "envs" | "env_clear" | "env_remove" | "stdin"
                | "stdout" | "stderr" => (),
                _ => return Ok(Value::Unknown),
            }
            if argv.len() > ARG_LIMIT {
                return Err(Failure::Limit);
            }
            let value = Value::Command(argv);
            if let Some(obj) = receiver.and_then(builder_binding) {
                if let Some(binding @ Value::Command(_)) = vars.get_mut(src.text(obj)) {
                    *binding = value.clone();
                }
            }
            return Ok(value);
        }
        if let Some(obj) = receiver {
            if let Some(Value::Args(words)) = vars.get_mut(src.text(obj)) {
                match (name, args.first()) {
                    ("clear", _) => words.clear(),
                    ("push", Some(word)) => words.push(word.word()),
                    ("extend" | "extend_from_slice", Some(Value::Args(extra))) => {
                        words.extend(extra)
                    }
                    ("extend" | "extend_from_slice", _) => words.push(""),
                    ("len" | "is_empty" | "iter" | "get" | "first" | "last" | "contains", _) => (),
                    _ => {
                        vars.insert(src.text(obj), Value::Unknown);
                        return Ok(Value::Unknown);
                    }
                }
                words.truncate(ARG_LIMIT + 1);
                return Ok(Value::Unknown);
            }
        } else if let Some(value) = vars.get(path) {
            return match value {
                Value::Callback(callback) => self.invoke(*callback, args, depth),
                _ => Ok(Value::Unknown),
            };
        }
        if let Some(helper) = self.helper(path, name, receiver.is_some()) {
            return self.invoke(helper, args, depth);
        }

        Ok(Value::Unknown)
    }
}
