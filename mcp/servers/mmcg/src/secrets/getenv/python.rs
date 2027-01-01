use super::{sensitive, MAX_CALL_BYTES};
use crate::secrets::python::parse;
use std::collections::HashMap;
use tree_sitter::Node;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_SNIPPETS: usize = 128;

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
}

impl<'a> Scanner<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            scopes: vec![Scope::default()],
            spans: Vec::new(),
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

    fn visit(&mut self, node: Node<'_>, depth: usize) -> bool {
        if depth > MAX_DEPTH {
            return false;
        }
        match node.kind() {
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
                self.scopes.push(Scope {
                    class: node.kind() == "class_definition",
                    ..Scope::default()
                });
                if let Some(params) = node.child_by_field_name("parameters") {
                    self.shadow(params, depth);
                }
                let result = body.is_some_and(|body| self.visit(body, depth + 1));
                self.scopes.pop();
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
            | "dictionary_comprehension" => {
                self.scopes.push(Scope::default());
                let body = node.child_by_field_name("body");
                let found = node
                    .named_children(&mut node.walk())
                    .filter(|n| Some(*n) != body)
                    .chain(body)
                    .any(|n| self.visit(n, depth + 1));
                self.scopes.pop();
                return found;
            }
            _ => {}
        }
        node.named_children(&mut node.walk())
            .any(|child| self.visit(child, depth + 1))
    }

    fn assignment(&mut self, mut node: Node<'_>, depth: usize) -> bool {
        let mut targets = Vec::new();
        for level in depth..=MAX_DEPTH {
            let (name, value) = if node.kind() == "named_expression" {
                ("name", "value")
            } else {
                ("left", "right")
            };
            let rhs = node.child_by_field_name(value);
            if node
                .named_children(&mut node.walk())
                .any(|child| Some(child) != rhs && self.visit(child, level + 1))
            {
                return true;
            }
            let Some(rhs) = rhs else {
                return false;
            };
            if let Some(target) = node.child_by_field_name(name) {
                targets.push(ungroup(target));
            }
            if rhs.kind() == "assignment" {
                node = rhs;
                continue;
            }
            if self.visit(rhs, level + 1) {
                return true;
            }
            let binding = if node.kind() == "augmented_assignment" || node.has_error() {
                Binding::Other
            } else {
                self.resolve(rhs)
            };
            for target in targets {
                if target.kind() == "identifier" {
                    self.bind(self.text(target), binding);
                } else if self.getenv_attribute(target) {
                    self.scopes.last_mut().unwrap().getenv = Some(binding);
                } else {
                    self.shadow(target, depth);
                }
            }
            break;
        }
        false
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
        let mut credential = self.literal(key?, 0).is_some_and(|name| sensitive(&name));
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
