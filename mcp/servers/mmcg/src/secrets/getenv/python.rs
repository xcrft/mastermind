use super::{sensitive, MAX_CALL_BYTES};
use crate::secrets::python::parse;
use std::collections::{HashMap, HashSet};
use tree_sitter::Node;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_SNIPPETS: usize = 128;
const MAX_LOCAL_STRINGS: usize = 256;

pub(super) fn secret_default(source: &str) -> bool {
    if source.len() > MAX_BYTES {
        return false;
    }
    let Some(tree) = parse(source) else {
        return false;
    };
    let root = tree.root_node();
    let mut scanner = Scanner::new(source);
    if scanner.visit(root, 0) {
        return true;
    }
    let prose = root
        .has_error()
        .then_some(source)
        .into_iter()
        .flat_map(str::lines)
        .filter_map(example)
        .filter(|code| code.contains("getenv"));
    scanner
        .spans
        .into_iter()
        .chain(prose)
        .take(MAX_SNIPPETS)
        .any(|code| parse(code).is_some_and(|tree| Scanner::new(code).visit(tree.root_node(), 0)))
}

fn example(line: &str) -> Option<&str> {
    let line = line.trim();
    let value = line
        .strip_prefix("- **")
        .and_then(|field| field.split_once(":**"))
        .map_or(line, |(_, text)| text.trim());
    let label = |prefix: &str| {
        prefix.starts_with(char::is_uppercase)
            && prefix
                .chars()
                .all(|c| c.is_alphabetic() || c.is_whitespace())
    };
    value
        .split_once(':')
        .filter(|(prefix, _)| label(prefix))
        .map(|(_, code)| code.trim())
        .or_else(|| {
            value
                .find(" os.getenv")
                .filter(|&i| label(&value[..i]))
                .map(|i| &value[i + 1..])
        })
        .or_else(|| (value != line).then_some(value))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Binding {
    Os,
    Getenv,
    Other,
}

#[derive(Default)]
struct Scope<'a> {
    class: bool,
    names: HashMap<&'a str, Binding>,
    getenv: Option<Binding>,
}

struct Scanner<'a> {
    source: &'a str,
    scopes: Vec<Scope<'a>>,
    spans: Vec<&'a str>,
    nonempty_strings: HashMap<&'a str, bool>,
    deferred_writes: Option<HashSet<&'a str>>,
}

impl<'a> Scanner<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            scopes: vec![Scope::default()],
            spans: Vec::new(),
            nonempty_strings: HashMap::new(),
            deferred_writes: Some(HashSet::new()),
        }
    }

    fn text(&self, node: Node<'_>) -> &'a str {
        &self.source[node.byte_range()]
    }

    fn lookup(&self, name: &str) -> Binding {
        self.scopes
            .iter()
            .rev()
            .enumerate()
            .filter(|(index, scope)| *index == 0 || !scope.class)
            .find_map(|(_, scope)| scope.names.get(name).copied())
            .unwrap_or(if name == "os" {
                Binding::Os
            } else {
                Binding::Other
            })
    }

    fn bind(&mut self, name: &'a str, value: Binding) {
        self.nonempty_strings.remove(name);
        if value != Binding::Other || self.lookup(name) != Binding::Other {
            self.scopes.last_mut().unwrap().names.insert(name, value);
        }
    }

    fn getenv_attribute(&self, node: Node<'_>) -> bool {
        node.kind() == "attribute"
            && node
                .child_by_field_name("attribute")
                .is_some_and(|attr| self.text(attr) == "getenv")
            && node
                .child_by_field_name("object")
                .map(ungroup)
                .is_some_and(|obj| {
                    obj.kind() == "identifier" && self.lookup(self.text(obj)) == Binding::Os
                })
    }

    fn getenv_binding(&self) -> Binding {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.getenv)
            .unwrap_or(Binding::Getenv)
    }

    fn resolve(&self, node: Node<'_>) -> Binding {
        let node = ungroup(node);
        if node.kind() == "identifier" {
            self.lookup(self.text(node))
        } else if self.getenv_attribute(node) {
            self.getenv_binding()
        } else {
            Binding::Other
        }
    }

    fn import(&mut self, node: Node<'_>) {
        let module = node
            .child_by_field_name("module_name")
            .map(|m| self.text(m));
        for part in node.children_by_field_name("name", &mut node.walk()) {
            let path = self.text(part.child_by_field_name("name").unwrap_or(part));
            let alias = part.child_by_field_name("alias").map(|n| self.text(n));
            let imported = if alias.is_none() && module.is_none() {
                path.split('.').next().unwrap_or(path).trim()
            } else {
                path
            };
            let name = alias.unwrap_or(imported);
            let binding = match (module, imported) {
                (None, "os") => Binding::Os,
                (Some("os"), "getenv") => self.getenv_binding(),
                _ => Binding::Other,
            };
            self.bind(name, binding);
        }
    }

    fn shadow(&mut self, node: Node<'_>, depth: usize) {
        if depth > MAX_DEPTH {
            self.nonempty_strings.clear();
            return;
        }
        match node.kind() {
            "identifier" => self.bind(self.text(node), Binding::Other),
            "typed_parameter" | "default_parameter" | "typed_default_parameter" => {
                if let Some(name) = node.named_child(0) {
                    self.shadow(name, depth + 1);
                }
            }
            "parameters"
            | "lambda_parameters"
            | "list_splat_pattern"
            | "dictionary_splat_pattern"
            | "as_pattern_target"
            | "pattern_list"
            | "tuple_pattern"
            | "list_pattern" => {
                for child in node.named_children(&mut node.walk()) {
                    self.shadow(child, depth + 1);
                }
            }
            _ => {}
        }
    }

    fn record_deferred_write(&mut self, name: &'a str) {
        let Some(writes) = &mut self.deferred_writes else {
            return;
        };
        if writes.len() == MAX_LOCAL_STRINGS && !writes.contains(name) {
            self.deferred_writes = None;
            self.nonempty_strings.clear();
        } else {
            writes.insert(name);
        }
    }

    fn forget_expression_writes(&mut self, node: Node<'_>, depth: usize, deferred: bool) {
        if depth > MAX_DEPTH {
            self.nonempty_strings.clear();
            if deferred {
                self.deferred_writes = None;
            }
            return;
        }
        if node.kind() == "named_expression" {
            if let Some(name) = node.child_by_field_name("name") {
                let name = self.text(name);
                self.nonempty_strings.remove(name);
                if deferred {
                    self.record_deferred_write(name);
                }
            }
        }
        for child in node.named_children(&mut node.walk()) {
            if node.kind() != "lambda" || node.child_by_field_name("body") != Some(child) {
                self.forget_expression_writes(child, depth + 1, deferred);
            }
        }
    }

    fn visit(&mut self, node: Node<'_>, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            self.nonempty_strings.clear();
            return false;
        }
        if matches!(
            node.kind(),
            "call" | "conditional_expression" | "boolean_operator"
        ) && !self.nonempty_strings.is_empty()
            && self.text(node).contains(":=")
        {
            self.forget_expression_writes(node, depth, false);
        }
        match node.kind() {
            "block" => {
                self.nonempty_strings.clear();
                let found = node
                    .named_children(&mut node.walk())
                    .any(|child| self.visit(child, depth + 1));
                self.nonempty_strings.clear();
                return found;
            }
            "delete_statement" | "wildcard_import" | "ERROR" => self.nonempty_strings.clear(),
            "string" if self.spans.len() < MAX_SNIPPETS => {
                if let Some(span) = self
                    .text(node)
                    .strip_prefix('`')
                    .and_then(|s| s.strip_suffix('`'))
                    .filter(|s| s.contains("getenv"))
                {
                    self.spans.push(span);
                }
            }
            "assignment" | "augmented_assignment" | "named_expression" => {
                return self.assignment(node, depth)
            }
            "import_statement" | "import_from_statement" if !node.has_error() => self.import(node),
            "call" if !node.has_error() && self.secret_call(node) == Some(true) => return true,
            "function_definition" | "class_definition" | "lambda" => {
                let body = node.child_by_field_name("body");
                for child in node
                    .named_children(&mut node.walk())
                    .filter(|n| Some(*n) != body)
                {
                    if self.visit(child, depth + 1) {
                        return true;
                    }
                }
                if let Some(name) = node.child_by_field_name("name") {
                    self.shadow(name, depth);
                }
                self.nonempty_strings.clear();
                let outer_writes = self.deferred_writes.replace(HashSet::new());
                self.scopes.push(Scope {
                    class: node.kind() == "class_definition",
                    ..Scope::default()
                });
                if let Some(params) = node.child_by_field_name("parameters") {
                    self.shadow(params, depth);
                }
                let result = body.is_some_and(|body| self.visit(body, depth + 1));
                self.scopes.pop();
                self.deferred_writes = outer_writes;
                return result;
            }
            "for_statement" | "for_in_clause" => {
                let iterable = node.child_by_field_name("right");
                if iterable.is_some_and(|rhs| self.visit(rhs, depth + 1)) {
                    return true;
                }
                if let Some(name) = node.child_by_field_name("left") {
                    self.shadow(name, depth);
                }
                return node
                    .named_children(&mut node.walk())
                    .any(|child| Some(child) != iterable && self.visit(child, depth + 1));
            }
            "as_pattern_target" => self.shadow(node, depth),
            "generator_expression"
            | "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension" => return self.comprehension(node, depth),
            _ => {}
        }
        node.named_children(&mut node.walk())
            .any(|child| self.visit(child, depth + 1))
    }

    fn comprehension(&mut self, node: Node<'_>, depth: usize) -> bool {
        let body = node.child_by_field_name("body");
        let first = node
            .named_children(&mut node.walk())
            .find(|n| n.kind() == "for_in_clause");
        if let Some(iterable) = first.and_then(|clause| clause.child_by_field_name("right")) {
            if self.visit(iterable, depth + 2) {
                return true;
            }
        }
        let generator = node.kind() == "generator_expression";
        if (generator || !self.nonempty_strings.is_empty()) && self.text(node).contains(":=") {
            for child in node
                .named_children(&mut node.walk())
                .filter(|n| Some(*n) != first)
            {
                self.forget_expression_writes(child, depth + 1, generator);
            }
        }
        let outer = if generator || self.scopes.last().unwrap().class {
            std::mem::take(&mut self.nonempty_strings)
        } else {
            self.nonempty_strings.clone()
        };
        self.scopes.push(Scope::default());
        let target = first.and_then(|clause| clause.child_by_field_name("left"));
        let found = target
            .is_some_and(|target| self.write_target(target, Binding::Other, depth + 2))
            || node
                .named_children(&mut node.walk())
                .filter(|n| Some(*n) != body && Some(*n) != first)
                .chain(body)
                .any(|n| self.visit(n, depth + 1));
        self.scopes.pop();
        if self.deferred_writes.is_some() {
            self.nonempty_strings = outer;
        }
        found
    }

    fn write_target(&mut self, target: Node<'_>, binding: Binding, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            self.nonempty_strings.clear();
            return false;
        }
        let target = ungroup(target);
        match target.kind() {
            "identifier" => self.bind(self.text(target), binding),
            "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
                return target
                    .named_children(&mut target.walk())
                    .any(|child| self.write_target(child, Binding::Other, depth + 1));
            }
            _ => {
                if self.visit(target, depth) {
                    return true;
                }
                if self.getenv_attribute(target) {
                    self.scopes.last_mut().unwrap().getenv = Some(binding);
                }
            }
        }
        false
    }

    fn assignment(&mut self, mut node: Node<'_>, depth: usize) -> bool {
        let mut targets = Vec::new();
        for level in depth..=MAX_DEPTH {
            let (name, value) = if node.kind() == "named_expression" {
                ("name", "value")
            } else {
                ("left", "right")
            };
            let Some(rhs) = node.child_by_field_name(value) else {
                return node
                    .named_children(&mut node.walk())
                    .any(|child| self.visit(child, level + 1));
            };
            let target = node.child_by_field_name(name);
            if node.kind() == "augmented_assignment" {
                if node
                    .named_children(&mut node.walk())
                    .any(|child| self.visit(child, level + 1))
                {
                    return true;
                }
                if let Some(target) = target.map(ungroup) {
                    if self.getenv_attribute(target) {
                        self.scopes.last_mut().unwrap().getenv = Some(Binding::Other);
                    } else {
                        self.shadow(target, level);
                    }
                }
                return false;
            }
            if let Some(target) = target {
                targets.push((ungroup(target), level + 1));
            }
            if rhs.kind() == "assignment" {
                node = rhs;
                continue;
            }
            if self.visit(rhs, level + 1) {
                return true;
            }
            let binding = if node.has_error() {
                Binding::Other
            } else {
                self.resolve(rhs)
            };
            let simple = targets.len() == 1 && node.kind() == "assignment" && !node.has_error();
            for (dest, depth) in targets {
                if self.write_target(dest, binding, depth) {
                    return true;
                }
                if simple
                    && dest.kind() == "identifier"
                    && self.nonempty_strings.len() < MAX_LOCAL_STRINGS
                    && self
                        .deferred_writes
                        .as_ref()
                        .is_some_and(|writes| !writes.contains(self.text(dest)))
                {
                    if let Some(secret) = self.string_fact(rhs) {
                        self.nonempty_strings.insert(self.text(dest), secret);
                    }
                }
            }
            return node.named_children(&mut node.walk()).any(|child| {
                Some(child) != target && child != rhs && self.visit(child, level + 1)
            });
        }
        self.nonempty_strings.clear();
        false
    }

    fn string_fact(&self, value: Node<'_>) -> Option<bool> {
        if self.text(value).len() > MAX_CALL_BYTES {
            return None;
        }
        self.literal(value, 0)
            .filter(|text| !text.is_empty())
            .map(|text| sensitive(&text))
    }

    fn secret_call(&self, call: Node<'_>) -> Option<bool> {
        let function = call.child_by_field_name("function")?;
        if call.end_byte() - function.end_byte() > MAX_CALL_BYTES
            || self.resolve(function) != Binding::Getenv
        {
            return None;
        }
        let mut key = None;
        let mut default = None;
        let args = call.child_by_field_name("arguments")?;
        for arg in args
            .named_children(&mut args.walk())
            .filter(|arg| !arg.is_extra())
        {
            if arg.kind() == "keyword_argument" {
                let value = arg.child_by_field_name("value")?;
                match self.text(arg.child_by_field_name("name")?) {
                    "key" if key.is_none() => key = Some(value),
                    "default" if default.is_none() => default = Some(value),
                    _ => return None,
                }
            } else if key.is_none() {
                key = Some(arg);
            } else if default.is_none() {
                default = Some(arg);
            } else {
                return None;
            }
        }
        let key = ungroup(key?);
        let mut credential = if key.kind() == "identifier" {
            self.nonempty_strings.get(self.text(key)) == Some(&true)
        } else {
            self.string_fact(key) == Some(true)
        };
        let mut fallback = default.is_some_and(|value| self.fallback(value, 0));
        let mut value = call;
        while let Some(parent) = value.parent() {
            match parent.kind() {
                "parenthesized_expression" => {}
                "boolean_operator" if self.operator(parent) == Some("or") => {
                    if parent.child_by_field_name("left") == Some(value)
                        && parent.end_byte() - function.end_byte() <= MAX_CALL_BYTES
                    {
                        fallback |= self.fallback(parent.child_by_field_name("right")?, 0);
                    }
                }
                "conditional_expression"
                    if parent
                        .named_children(&mut parent.walk())
                        .filter(|n| !n.is_extra())
                        .nth(1)
                        != Some(value) => {}
                "pair" if parent.child_by_field_name("value") == Some(value) => {
                    credential |=
                        self.string_fact(parent.child_by_field_name("key")?) == Some(true);
                    break;
                }
                "assignment"
                | "augmented_assignment"
                | "named_expression"
                | "default_parameter"
                | "typed_default_parameter"
                | "keyword_argument" => {
                    let target = parent
                        .child_by_field_name("left")
                        .or_else(|| parent.child_by_field_name("name"))?;
                    let target = ungroup(target);
                    if target.kind() == "subscript"
                        && parent.child_by_field_name("right") == Some(value)
                        && self.text(target).len() <= MAX_CALL_BYTES
                        && !target.children(&mut target.walk()).any(|n| n.kind() == ",")
                    {
                        credential |= self.string_fact(target.child_by_field_name("subscript")?)
                            == Some(true);
                    }
                    let target = target.child_by_field_name("attribute").unwrap_or(target);
                    credential |= target.kind() == "identifier" && sensitive(self.text(target));
                    if parent.kind() != "assignment" {
                        break;
                    }
                }
                _ => break,
            }
            value = parent;
        }
        Some(fallback && credential)
    }

    fn operator(&self, node: Node<'_>) -> Option<&'a str> {
        node.child_by_field_name("operator").map(|op| self.text(op))
    }

    fn fallback(&self, node: Node<'_>, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        let node = ungroup(node);
        match node.kind() {
            "identifier" => self.nonempty_strings.contains_key(self.text(node)),
            "conditional_expression" => node
                .named_children(&mut node.walk())
                .filter(|n| !n.is_extra())
                .step_by(2)
                .any(|value| self.fallback(value, depth + 1)),
            "boolean_operator" if self.operator(node) == Some("or") => node
                .named_children(&mut node.walk())
                .any(|n| self.fallback(n, depth + 1)),
            _ => self.literal(node, depth).is_some_and(|s| !s.is_empty()),
        }
    }

    fn constant(&self, node: Node<'_>, depth: usize) -> Option<String> {
        let node = ungroup(node);
        match node.kind() {
            "integer" | "float" | "true" | "false" | "none" => Some(self.text(node).to_owned()),
            _ => self.literal(node, depth),
        }
    }

    fn interpolate(
        &self,
        template: &str,
        marker: &str,
        args: Node<'_>,
        depth: usize,
    ) -> Option<String> {
        let mut parts = template.split(marker);
        let mut result = parts.next()?.to_owned();
        if matches!(args.kind(), "tuple" | "argument_list") {
            for arg in args
                .named_children(&mut args.walk())
                .filter(|n| !n.is_extra())
            {
                result.push_str(&self.constant(arg, depth)?);
                result.push_str(parts.next()?);
            }
        } else {
            result.push_str(&self.constant(args, depth)?);
            result.push_str(parts.next()?);
        }
        parts.next().is_none().then_some(result)
    }

    fn literal(&self, node: Node<'_>, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH || node.has_error() {
            return None;
        }
        let node = ungroup(node);
        match node.kind() {
            "string" => {
                let mut result = String::new();
                for part in node.named_children(&mut node.walk()) {
                    match part.kind() {
                        "string_start" if self.text(part) != "`" => {}
                        "string_end" => {}
                        "string_content" => result.push_str(self.text(part)),
                        "interpolation" if part.named_child_count() == 1 => {
                            result.push_str(
                                &self
                                    .constant(part.child_by_field_name("expression")?, depth + 1)?,
                            );
                        }
                        _ => return None,
                    }
                }
                Some(result)
            }
            "concatenated_string" => node
                .named_children(&mut node.walk())
                .filter(|n| !n.is_extra())
                .map(|child| self.literal(child, depth + 1))
                .collect(),
            "binary_operator" => {
                let mut left = self.literal(node.child_by_field_name("left")?, depth + 1)?;
                let right = node.child_by_field_name("right")?;
                match self.operator(node)? {
                    "+" => left.push_str(&self.literal(right, depth + 1)?),
                    "%" => return self.interpolate(&left, "%s", ungroup(right), depth + 1),
                    _ => return None,
                }
                Some(left)
            }
            "call" => {
                let function = node.child_by_field_name("function")?;
                if self.text(function.child_by_field_name("attribute")?) != "format" {
                    return None;
                }
                let template = self.literal(function.child_by_field_name("object")?, depth + 1)?;
                self.interpolate(
                    &template,
                    "{}",
                    node.child_by_field_name("arguments")?,
                    depth + 1,
                )
            }
            _ => None,
        }
    }
}

fn ungroup(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..MAX_DEPTH {
        match node.kind() {
            "parenthesized_expression" => {}
            "tuple_pattern"
                if !node
                    .children(&mut node.walk())
                    .any(|child| child.kind() == ",") => {}
            _ => break,
        }
        let Some(inner) = node
            .named_children(&mut node.walk())
            .find(|n| !n.is_extra())
        else {
            break;
        };
        node = inner;
    }
    node
}
