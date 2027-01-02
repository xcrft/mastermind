use super::{Candidate, Hit};
use std::ops::{ControlFlow, Range};
use tree_sitter::{Node, ParseOptions, Parser};

const MAX_BYTES: usize = 512 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_FUNCTION_NODES: usize = 2_048;
const MAX_LOOKUP_BYTES: usize = 256;
const MAX_PROGRESS_CHECKS: usize = 4_000;

pub(super) fn parse(source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .ok()?;
    let mut remaining = MAX_PROGRESS_CHECKS * source.len().div_ceil(MAX_BYTES).max(1);
    let mut budget = |_: &tree_sitter::ParseState| {
        if remaining == 0 {
            return ControlFlow::Break(());
        }
        remaining -= 1;
        ControlFlow::Continue(())
    };
    parser.parse_with_options(
        &mut |i, _| source.as_bytes().get(i..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut budget)),
    )
}

pub(super) fn parser_references(source: &str, mut hits: &[Hit]) -> bool {
    if source.len() > MAX_BYTES {
        return false;
    }
    let Some(tree) = parse(source) else {
        return false;
    };
    let root = tree.root_node();
    let mut os_imported = false;
    let api_key = hits
        .iter()
        .any(|(kind, _)| matches!(kind, Candidate::ApiKey));
    !root.has_error()
        && root.descendant_count() <= 100_000
        && (!api_key || api_key_uses(source, root, None, &mut os_imported, 0))
        && check_bindings(source, root, None, &mut hits, 0)
        && hits.is_empty()
}

fn check_bindings<'tree>(
    source: &str,
    node: Node<'tree>,
    function: Option<Node<'tree>>,
    hits: &mut &[Hit],
    depth: usize,
) -> bool {
    if depth > MAX_DEPTH
        || (matches!(node.kind(), "string" | "comment")
            && hits
                .first()
                .is_some_and(|(_, hit)| node.byte_range().contains(&hit.start)))
    {
        return false;
    }
    let function = match node.kind() {
        "function_definition" => Some(node),
        "lambda"
        | "class_definition"
        | "generator_expression"
        | "list_comprehension"
        | "set_comprehension"
        | "dictionary_comprehension" => None,
        _ => function,
    };
    let (name, value, parser_candidate) = match node.kind() {
        "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
            node.kind() == "assignment",
        ),
        "if_statement" => (
            inline_api_key_return(source, node).map(|(key, _)| key),
            None,
            false,
        ),
        "typed_parameter" => (node.named_child(0), None, true),
        "typed_default_parameter"
        | "default_parameter"
        | "keyword_argument"
        | "named_expression" => (
            node.child_by_field_name("name"),
            node.child_by_field_name("value"),
            node.kind() != "named_expression",
        ),
        "pair" => (
            node.child_by_field_name("key")
                .filter(|key| !token_type(source, *key)),
            node.child_by_field_name("value"),
            false,
        ),
        _ => (None, None, false),
    };
    if let Some(key) = name {
        let name = &source[key.byte_range()];
        let api_key = key.kind() == "identifier"
            && name == "api_key"
            && matches!(hits.first(), Some((Candidate::ApiKey, hit)) if key.byte_range() == *hit);
        // A call can hide a literal after the first word the prose detector sees.
        if let Some(rhs) = value.filter(|v| {
            !(api_key && node.kind() == "assignment")
                && source[v.byte_range()].contains(['\'', '"'])
        }) {
            let lower = name.to_ascii_lowercase();
            if super::SECRET_KEYS.iter().any(|&k| {
                lower.contains(k)
                    && (k != "token"
                        || node.kind() != "assignment"
                        || !lexer_punctuation(source, name, rhs))
            }) {
                return false;
            }
        }
        match hits.first() {
            Some((Candidate::ApiKey, _))
                if api_key
                    && matches!(
                        node.kind(),
                        "typed_parameter"
                            | "typed_default_parameter"
                            | "assignment"
                            | "if_statement"
                            | "keyword_argument"
                    ) =>
            {
                *hits = &hits[1..];
            }
            Some((Candidate::TokenKey, hit))
                if key.start_byte() <= hit.start && key.end_byte() == hit.end =>
            {
                if !parser_candidate
                    || key.kind() != "identifier"
                    || !parser_binding(source, node, name, value, function)
                {
                    return false;
                }
                *hits = &hits[1..];
            }
            Some((Candidate::Alphabet, hit))
                if matches!(name, "CHAR_POOL" | "RANDSTR_CHAR_POOL")
                    && key.kind() == "identifier"
                    && value.is_some_and(|rhs| module_pool(node, rhs, hit)) =>
            {
                *hits = &hits[1..];
            }
            _ => {}
        }
    }
    node.named_children(&mut node.walk())
        .all(|child| check_bindings(source, child, function, hits, depth + 1))
}

fn api_key_uses(
    source: &str,
    node: Node<'_>,
    mut body: Option<usize>,
    os_imported: &mut bool,
    depth: usize,
) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    let text = |n: Node<'_>| &source[n.byte_range()];
    let key = |n: Node<'_>| n.kind() == "identifier" && text(n) == "api_key";
    let in_body = body.is_some_and(|start| start <= node.start_byte());
    match node.kind() {
        "block"
            if !node
                .named_children(&mut node.walk())
                .any(|child| !child.is_extra()) =>
        {
            return false
        }
        "if_statement" => {
            if let Some((_, block)) = inline_api_key_return(source, node) {
                return in_body
                    && node.named_child_count() == 2
                    && block.child_count() == 1
                    && block
                        .named_child(0)
                        .is_some_and(|stmt| stmt.child_count() == 1);
            }
        }
        "function_definition" => {
            let Some(params) = node.child_by_field_name("parameters") else {
                return false;
            };
            body = None;
            for param in params.named_children(&mut params.walk()) {
                if !param.named_child(0).is_some_and(key) {
                    continue;
                }
                if body.is_some()
                    || node.descendant_count() > MAX_FUNCTION_NODES
                    || !matches!(param.kind(), "typed_parameter" | "typed_default_parameter")
                    || !param.child_by_field_name("type").is_some_and(|ty| {
                        matches!(
                            text(ty).replace(' ', "").as_str(),
                            "str" | "str|None" | "Optional[str]"
                        )
                    })
                    || param
                        .child_by_field_name("value")
                        .is_some_and(|v| v.kind() != "none")
                {
                    return false;
                }
                body = node.child_by_field_name("body").map(|n| n.start_byte());
            }
        }
        "lambda"
        | "class_definition"
        | "generator_expression"
        | "list_comprehension"
        | "set_comprehension"
        | "dictionary_comprehension" => body = None,
        "typed_parameter" | "typed_default_parameter" if node.named_child(0).is_some_and(key) => {
            return body.is_some();
        }
        "keyword_argument" if node.child_by_field_name("name").is_some_and(key) => {
            return in_body && node.child_by_field_name("value").is_some_and(key);
        }
        "assignment" if node.child_by_field_name("left").is_some_and(key) => {
            return in_body
                && *os_imported
                && node.child_count() == 3
                && node
                    .parent()
                    .is_some_and(|p| p.kind() == "expression_statement")
                && node
                    .child_by_field_name("right")
                    .is_some_and(|rhs| api_key_fallback(source, rhs));
        }
        "not_operator" | "comparison_operator"
            if in_body
                && matches!(
                    text(node),
                    "not api_key" | "api_key is None" | "api_key is not None"
                ) =>
        {
            return true
        }
        "import_statement"
            if text(node) == "import os" && node.parent().is_some_and(|p| p.kind() == "module") =>
        {
            *os_imported = true;
            return true;
        }
        "call" if environment_read(text(node)).is_some() => {
            return *os_imported && no_trailing_fallback(node);
        }
        "wildcard_import" => return false,
        "identifier" => return text(node).is_ascii() && !matches!(text(node), "os" | "api_key"),
        _ => {}
    }
    node.named_children(&mut node.walk())
        .all(|child| api_key_uses(source, child, body, os_imported, depth + 1))
}

fn inline_api_key_return<'tree>(
    source: &str,
    node: Node<'tree>,
) -> Option<(Node<'tree>, Node<'tree>)> {
    let condition = node.child_by_field_name("condition")?;
    let key = condition.child_by_field_name("argument")?;
    let block = node.child_by_field_name("consequence")?;
    let statement = block.named_child(0)?;
    (condition.kind() == "not_operator"
        && key.kind() == "identifier"
        && &source[key.byte_range()] == "api_key"
        && block.kind() == "block"
        && statement.kind() == "return_statement"
        && node.start_position().row == statement.start_position().row)
        .then_some((key, block))
}

fn api_key_fallback(source: &str, mut node: Node<'_>) -> bool {
    if node.byte_range().len() > MAX_LOOKUP_BYTES {
        return false;
    }
    for _ in 0..2 {
        if node.kind() != "boolean_operator"
            || node.child_count() != 3
            || node
                .child_by_field_name("operator")
                .is_none_or(|op| op.kind() != "or")
            || !node
                .child_by_field_name("right")
                .is_some_and(|rhs| api_key_lookup(source, rhs))
        {
            return false;
        }
        let Some(left) = node.child_by_field_name("left") else {
            return false;
        };
        if left.kind() == "identifier" && &source[left.byte_range()] == "api_key" {
            return true;
        }
        node = left;
    }
    false
}

fn api_key_lookup(source: &str, node: Node<'_>) -> bool {
    node.kind() == "call"
        && environment_read(&source[node.byte_range()]).is_some_and(|(function, label)| {
            function == "os.getenv" && (label == "API_KEY" || label.ends_with("_API_KEY"))
        })
}

fn environment_read(call: &str) -> Option<(&str, &str)> {
    if call.len() > MAX_LOOKUP_BYTES {
        return None;
    }
    let (function, args) = call.split_once('(')?;
    if !matches!(function, "os.getenv" | "os.environ.get") {
        return None;
    }
    let label = args
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix("')"))
        .or_else(|| args.strip_prefix('"').and_then(|s| s.strip_suffix("\")")))?;
    (label.starts_with(|c: char| c.is_ascii_uppercase())
        && label
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
    .then_some((function, label))
}

fn no_trailing_fallback(mut node: Node<'_>) -> bool {
    for _ in 0..MAX_DEPTH {
        let Some(parent) = node.parent() else {
            return true;
        };
        match parent.kind() {
            "parenthesized_expression" => {}
            "boolean_operator" if parent.child_by_field_name("right") == Some(node) => {}
            "boolean_operator" => return false,
            _ => return true,
        }
        node = parent;
    }
    false
}

fn module_pool(node: Node<'_>, rhs: Node<'_>, hit: &Range<usize>) -> bool {
    let Some(statement) = node.parent() else {
        return false;
    };
    let start = statement.start_position();
    node.kind() == "assignment"
        && node.child_count() == 3
        && rhs.kind() == "string"
        && rhs.start_byte() + 1 == hit.start
        && rhs.end_byte() == hit.end + 1
        && statement.kind() == "expression_statement"
        && statement
            .parent()
            .is_some_and(|parent| parent.kind() == "module")
        && (start.column == 0
            || statement
                .prev_sibling()
                .is_some_and(|prev| prev.kind() == ";" && prev.end_position().row == start.row))
}

fn lexer_punctuation(source: &str, name: &str, rhs: Node<'_>) -> bool {
    if !name.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
        return false;
    }
    let punctuation = |n: Node<'_>| {
        n.kind() == "string"
            && matches!(source[n.byte_range()].as_bytes(),
            [b'\'', c, b'\''] | [b'"', c, b'"'] if c.is_ascii_punctuation())
    };
    if matches!(name, "PARAMETER_TOKEN" | "NAMED_PLACEHOLDER_TOKEN") {
        return punctuation(rhs);
    }
    name.ends_with("_TOKENS")
        && rhs.kind() == "dictionary"
        && rhs
            .named_children(&mut rhs.walk())
            .all(|item| match item.kind() {
                "dictionary_splat" => {
                    source[item.byte_range()].strip_prefix("**tokens.Tokenizer.") == Some(name)
                }
                "pair" => {
                    item.child_by_field_name("key").is_some_and(punctuation)
                        && item
                            .child_by_field_name("value")
                            .is_some_and(|v| token_type(source, v))
                }
                _ => false,
            })
}

fn parser_binding(
    source: &str,
    node: Node<'_>,
    name: &str,
    value: Option<Node<'_>>,
    function: Option<Node<'_>>,
) -> bool {
    let annotation = node
        .child_by_field_name("type")
        .map(|ty| source[ty.byte_range()].replace(' ', ""));
    let rhs = value.map(|v| &source[v.byte_range()]);
    if let Some(ty) = annotation.as_deref() {
        if name == "TOKEN_MAPPING" {
            return matches!(
                ty,
                "dict[TokenType,str]" | "t.Dict[TokenType,str]" | "t.ClassVar[dict[TokenType,str]]"
            ) && rhs == Some("{}");
        }
        if rhs.is_none() || rhs == Some("None") {
            return match name {
                "token" => matches!(ty, "Token" | "TokenType"),
                "token_type" => ty == "TokenType",
                _ => collection_name(name) && collection_type(ty),
            };
        }
        if !collection_name(name)
            || (!matches!(ty, "ClassVar" | "t.ClassVar") && !collection_type(ty))
        {
            return false;
        }
    }
    match name {
        "token" => matches!(rhs, Some("self._curr" | "self._prev")),
        "token_type" => matches!(rhs, Some("self._curr.token_type" | "self._prev.token_type")),
        _ if collection_name(name) && value.is_some_and(|v| token_set(source, v, 0)) => true,
        _ if node.kind() == "keyword_argument" && rhs == Some(name) => {
            function.is_some_and(|owner| forwarded_parameter(source, owner, node, name))
        }
        _ => false,
    }
}

fn forwarded_parameter(source: &str, owner: Node<'_>, argument: Node<'_>, name: &str) -> bool {
    let Some(params) = owner.child_by_field_name("parameters") else {
        return false;
    };
    if !name.is_ascii()
        || owner.descendant_count() > MAX_FUNCTION_NODES
        || owner
            .child_by_field_name("body")
            .is_none_or(|body| argument.start_byte() < body.start_byte())
    {
        return false;
    }
    for parameter in params.named_children(&mut params.walk()) {
        let Some(ty) = parameter.child_by_field_name("type") else {
            continue;
        };
        if parameter
            .named_child(0)
            .is_none_or(|n| &source[n.byte_range()] != name)
        {
            continue;
        }
        let annotation = source[ty.byte_range()].replace(' ', "");
        let default = parameter.child_by_field_name("value").map(|v| v.kind());
        let safe = (collection_name(name)
            && collection_type(&annotation)
            && matches!(default, None | Some("none")))
            || ((name.starts_with("skip_") || name.starts_with("any_"))
                && name.ends_with("_token")
                && annotation == "bool"
                && matches!(default, None | Some("true" | "false")));
        return safe && only_forwarded(source, owner, parameter, name, 0);
    }
    false
}

fn only_forwarded(
    source: &str,
    node: Node<'_>,
    parameter: Node<'_>,
    name: &str,
    depth: usize,
) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    if node == parameter {
        return true;
    }
    if node.kind() == "identifier" {
        let id = &source[node.byte_range()];
        // Python normalizes identifiers with NFKC, so a different spelling can rebind the parameter.
        return id.is_ascii() && id != name;
    }
    if node.kind() == "keyword_argument"
        && ["name", "value"].into_iter().all(|field| {
            node.child_by_field_name(field)
                .is_some_and(|n| &source[n.byte_range()] == name)
        })
    {
        return true;
    }
    node.named_children(&mut node.walk())
        .all(|child| only_forwarded(source, child, parameter, name, depth + 1))
}

fn collection_name(name: &str) -> bool {
    matches!(name, "tokens" | "TOKENS") || name.ends_with("_tokens") || name.ends_with("_TOKENS")
}

fn collection_type(annotation: &str) -> bool {
    let ty = annotation
        .strip_suffix("|None")
        .or_else(|| annotation.strip_prefix("t.Optional[")?.strip_suffix(']'))
        .unwrap_or(annotation);
    matches!(
        ty,
        "list[Token]"
            | "list[TokenType]"
            | "set[TokenType]"
            | "Collection[TokenType]"
            | "t.Collection[TokenType]"
            | "t.Set[TokenType]"
            | "t.List[TokenType]"
    )
}

fn token_type(source: &str, item: Node<'_>) -> bool {
    item.kind() == "attribute"
        && source[item.byte_range()]
            .strip_prefix("TokenType.")
            .is_some_and(|member| member.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
}

fn token_set(source: &str, node: Node<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match node.kind() {
        "set" => node
            .named_children(&mut node.walk())
            .all(|item| token_type(source, item)),
        "parenthesized_expression" => node
            .named_child(0)
            .is_some_and(|n| token_set(source, n, depth + 1)),
        "binary_operator" => {
            let Some(left) = node.child_by_field_name("left") else {
                return false;
            };
            let parser_constant =
                source[left.byte_range()]
                    .rsplit_once('.')
                    .is_some_and(|(owner, field)| {
                        (owner == "parser.Parser"
                            || (owner.ends_with("Parser")
                                && owner.bytes().all(|b| b.is_ascii_alphabetic())))
                            && field.ends_with("_TOKENS")
                            && field.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
                    });
            node.child_by_field_name("operator")
                .is_some_and(|op| matches!(op.kind(), "|" | "-"))
                && (parser_constant || token_set(source, left, depth + 1))
                && node
                    .child_by_field_name("right")
                    .is_some_and(|right| token_set(source, right, depth + 1))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use crate::secrets::{anchor_file_secret, secret_like};

    const POOL: &str =
        r#"RANDSTR_CHAR_POOL = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz""#;

    #[test]
    fn ordered_pools_and_token_keys_share_the_python_syntax_budget() {
        assert!(secret_like(POOL));
        assert!(anchor_file_secret("parser.pyi", POOL));
        let short = POOL.replace("RANDSTR_", "");
        let code = format!("{POOL}; token = self._curr\r\nπ = 1; token = self._prev; {short}");
        assert!(!anchor_file_secret("parser.py", &code));
        let at_limit = format!("{}{POOL}", "token = self._prev\n".repeat(127));
        assert!(!anchor_file_secret("parser.py", &at_limit));
        assert!(anchor_file_secret(
            "parser.py",
            &format!("{at_limit}\n{POOL}")
        ));
        let large = format!("{POOL}\n{}", "#\n".repeat(super::MAX_BYTES / 2));
        assert!(anchor_file_secret("parser.py", &large));
    }

    #[test]
    fn each_pool_must_be_a_complete_literal_in_a_module_assignment() {
        for other in [
            POOL.replace("789A", "78A9"),
            POOL.replace("xyz", "xyz="),
            POOL.replace("RANDSTR_CHAR_POOL", "OTHER"),
            POOL.replace("RANDSTR", "randstr"),
            POOL.replace("RANDSTR", "PRIVATE_KEY"),
            POOL.replace("RANDSTR", "ACCESS_TOKEN"),
            POOL.replace("RANDSTR", "API_KEY"),
            POOL.replace("= ", "= r"),
            POOL.replace(" = ", ": str = "),
            POOL.replace('"', "\"\"\""),
            format!("    {POOL}"),
            format!("{POOL} 'extra'"),
            format!("{POOL} + suffix"),
            format!("alias = {POOL}"),
            format!("obj.{POOL}"),
            format!("def f({POOL}): pass"),
            format!("call({POOL})"),
            format!("class C:\n    {POOL}"),
            format!("def f():\n    {POOL}"),
            format!("# {POOL}"),
            format!("text = '''\n{POOL}\n'''"),
            "if :".to_owned(),
        ] {
            let code = format!("{POOL}\n{other}");
            assert!(anchor_file_secret("parser.py", &code), "{other}");
        }
    }

    #[test]
    fn only_a_python_anchor_uses_parser_context() {
        for code in [
            "token = self._prev; token_type = self._curr.token_type",
            "def f(token_type: TokenType): pass",
            "def f(tokens: t.Optional[t.Collection[TokenType]] = None):\n    return parse(tokens=tokens)",
            "def f(alias_tokens: Collection[TokenType] | None = None, skip_token: bool = False):\n    return parse(skip_token=skip_token, alias_tokens=alias_tokens)",
            "def f(skip_token: bool): return parse(skip_token=skip_token) if flag else other(skip_token=skip_token)",
            "tokens = {TokenType.ID, TokenType.SELECT}",
            "return_value = parse(tokens={TokenType.ID})",
            "ID_TOKENS = (parser.Parser.ID_TOKENS - {TokenType.ID}) | {TokenType.NAME}",
            "ALIAS_TOKENS = Parser.ID_TOKENS - {\n    TokenType.SELECT,\n}",
            "TOKEN_MAPPING: t.ClassVar[dict[TokenType, str]] = {}",
            "token = self._curr\nlabels = {TokenType.ID: 'identifier'}",
        ] {
            assert!(secret_like(code), "{code}");
            assert!(anchor_file_secret("parser.pyi", code), "{code}");
            assert!(!anchor_file_secret("parser.py", code), "{code}");
        }
    }

    #[test]
    fn typed_api_key_references_are_only_exempt_in_python_anchors() {
        for source in [
            "def f(api_key: Optional[str] = None): pass",
            "def f(api_key: str): return Client(api_key=api_key)",
            "import os\nclass Client:\n    def __init__(self, api_key: str | None = None):\n        api_key = api_key or os.getenv('PROVIDER_API_KEY')\n        if not api_key: raise ValueError\n        self.client = connect(api_key=api_key)",
            "import os\ndef f(api_key: str):\n    api_key = api_key or os.getenv('API_KEY') or os.getenv(\"V2_API_KEY\")\n    if api_key is None: return\n    return connect(api_key=api_key)",
        ] {
            assert!(secret_like(source), "{source}");
            assert!(anchor_file_secret("client.pyi", source), "{source}");
            assert!(!anchor_file_secret("client.py", source), "{source}");
        }
    }

    #[test]
    fn only_a_bare_return_can_resolve_an_inline_api_key_guard_hit() {
        let safe =
            "def f(api_key: str):\n    if not api_key: return\n    return C(api_key=api_key)";
        assert!(secret_like(safe));
        for separator in [":", ": ", ":  "] {
            let code = safe.replace(": return", &format!("{separator}return"));
            assert!(!anchor_file_secret("client.py", &code), "{code}");
            let value = code.replace("return\n", "return 'x'\n");
            assert!(anchor_file_secret("client.py", &value), "{value}");
        }
        for other in [
            safe.replace("api_key: str", "api_key"),
            safe.replace("if not", "while not"),
            safe.replace(": return", ": return('x')"),
            safe.replace(": return", ": return; check()"),
            safe.replace(": return", ": reveal()"),
            safe.replace(": return", ": 'DemoValue7'"),
            safe.replace("if not", "def inner():\n        if not"),
            format!("{safe}\n# if not api_key: return"),
        ] {
            assert!(anchor_file_secret("client.py", &other), "{other}");
        }
    }

    #[test]
    fn api_key_forwarding_requires_one_typed_binding_in_the_same_body() {
        for source in [
            "def f(api_key): return C(api_key=api_key)",
            "def f(api_key: int): return C(api_key=api_key)",
            "def f(api_key: str = x): return C(api_key=api_key)",
            "def f(api_key: str = load('x')): return C(api_key=api_key)",
            "def f(api_key: str, api_key): return C(api_key=api_key)",
            "def f(api_key: str, x=C(api_key=api_key)): pass",
            "def f(api_key: str): return C(api_key=api_key or 'x')",
            "def f(api_key: str): return C(api_key=other_key)",
            "def f(api_key: str): return C(API_KEY=api_key)",
            "def f(api_key: str): return C(my_api_key=api_key)",
            "def f(api_key: str): return C(api_key_id=api_key)",
            "def f(api_key: str): pass\ndef g(): return C(api_key=api_key)",
            "def f(api_key: str):\n    def g(): return C(api_key=api_key)",
            "def f(api_key: str): return lambda: C(api_key=api_key)",
            "def f(api_key: str): return [C(api_key=api_key) for api_key in rows]",
            "def f(api_key: str): api_key = x; return C(api_key=api_key)",
            "def f(api_key: str): ａpi_key = x; return C(api_key=api_key)",
            "def f(api_key: str):\n    for api_key in rows: C(api_key=api_key)",
            "def f(api_key: str): return C(api_key=api_key) # api_key=api_key",
            "def f(api_key: str): return f'{C(api_key=api_key)}'",
            "def f(api_key: str): return C(api_key=api_key)\nif :",
            "def f(api_key: str): return C(api_key=api_key)\nif True:\n",
            "def f(api_key: str): return C(api_key=api_key)\ndef g():\n    # empty\n",
        ] {
            assert!(anchor_file_secret("client.py", source), "{source}");
        }
    }

    #[test]
    fn api_key_rebinding_requires_the_complete_unshadowed_lookup() {
        let safe = "import os\ndef f(api_key: str):\n    api_key = api_key or os.getenv('API_KEY')\n    return C(api_key=api_key)";
        let read = format!("{safe}\nmode = os.environ.get('MODE')");
        assert!(!anchor_file_secret("client.py", &read));
        for expr in [
            "env.getenv('API_KEY')",
            "os.environ.get('API_KEY')",
            "os.getenv(name)",
            "os.getenv('API_KEY', None)",
            "os.getenv('API_KEY', default='x')",
            "os.getenv('API_KEY') or 'x'",
            "os.getenv('API_KEY') or fallback",
            "os.getenv('API_KEY') or os.getenv('API_KEY') or os.getenv('API_KEY')",
            "os.getenv(f'API_KEY')",
            "os.getenv('API_' 'KEY')",
            "os.getenv('API_\\x4bEY')",
            "os.getenv('api_key')",
            "os.getenv('OTHER_KEY')",
            "os.getenv('XAPI_KEY')",
        ] {
            let code = safe.replace("os.getenv('API_KEY')", expr);
            assert!(anchor_file_secret("client.py", &code), "{expr}");
        }
        for source in [
            safe.replace("API_KEY", &format!("{}_API_KEY", "X".repeat(256))),
            safe.replace("import os", ""),
            safe.replace("import os", "import fake as os"),
            safe.replace("api_key: str", "api_key: str, os"),
            safe.replace("api_key: str", "api_key"),
            safe.replace("api_key or", "other or"),
            safe.replace("api_key or", "api_key and"),
            safe.replace("api_key or", "api_key or fallback or"),
            safe.replace("api_key = ", "alias = api_key = "),
            safe.replace("api_key = ", "api_key = (\n        ")
                .replace("KEY')", "KEY'))"),
            format!("{safe}\nos = fake"),
            format!("{safe}\nｏs = fake"),
            format!("{safe}\nos.getenv = other"),
            format!("{safe}\nos.environ.get = other"),
            format!("{safe}\nmode = os.environ.get('MODE', {{'password': load('x')}})"),
            format!("{safe}\nfrom fake import *"),
            format!("{safe}\napi_key = load('x')"),
            format!("{safe}\nconfig = {{'password': load('x')}}"),
            format!("{safe}\n# npm_abcdefghijklmnop"),
        ] {
            assert!(anchor_file_secret("client.py", &source), "{source}");
        }
    }

    #[test]
    fn typed_api_key_files_require_plain_environment_reads_even_outside_the_function() {
        for function in [
            "def f(api_key: str): return C(api_key=api_key)",
            "def f(api_key: str): api_key = api_key or os.getenv('API_KEY')",
        ] {
            let code = format!("import os\n{function}\ncache = ");
            assert!(!anchor_file_secret(
                "client.py",
                &format!("{code}os.getenv(\"MODE\")")
            ));
            assert!(!anchor_file_secret(
                "client.py",
                &format!("{code}name or os.getenv('MODE')")
            ));
            for expr in [
                "os.environ.get('API_KEY', 'sample')",
                "os.getenv('API_KEY', load('x'))",
                "os.environ.get('API_KEY') or 'sample'",
                "(name or os.getenv('API_KEY')) or 'sample'",
                "os.getenv('API_KEY', *['sample'])",
                "os.getenv('API_KEY', **{'default': 'sample'})",
                "os.environ.get('MODE', 'debug')",
                "os.environ.get(name)",
                "os.getenv('mode')",
                "os.getenv(f'MODE')",
                "os.getenv",
            ] {
                let source = format!("{code}{expr}");
                assert!(anchor_file_secret("client.py", &source), "{source}");
            }
        }
    }

    #[test]
    fn api_key_hits_share_the_parser_limits() {
        let code = "def f(api_key: str): return C(api_key=api_key)\n";
        let at_limit = format!("{}{code}", "token = self._prev\n".repeat(127));
        assert!(!anchor_file_secret("client.py", &at_limit));
        assert!(anchor_file_secret(
            "client.py",
            &format!("{at_limit}{code}")
        ));
        let large = format!("{code}{}", "#\n".repeat(super::MAX_BYTES / 2));
        assert!(anchor_file_secret("client.py", &large));
        let large_owner = format!(
            "def f(api_key: str):\n{}    return C(api_key=api_key)",
            "    x = 1\n".repeat(1024)
        );
        assert!(anchor_file_secret("client.py", &large_owner));
    }

    #[test]
    fn lexer_punctuation_can_coexist_with_parser_references() {
        let code = "token = self._curr\nPARAMETER_TOKEN = '@'\nNAMED_PLACEHOLDER_TOKEN = ':'\nSINGLE_TOKENS = {\n    **tokens.Tokenizer.SINGLE_TOKENS,\n    '$': TokenType.HEREDOC_STRING,\n}";
        assert!(!anchor_file_secret("parser.py", code));
        for binding in [
            "PARAMETER_TOKEN = ':' 'x'",
            "PARAMETER_TOKEN = load(':')",
            "PARAMETER_TOKEN = f':'",
            "API_KEY_TOKEN = '@'",
            "ACCESS_TOKEN = '@'",
            "REFRESH_TOKEN = '!'",
            "def parse(PARAMETER_TOKEN=':'): pass",
            "SINGLE_TOKENS = {'$': TokenType.ID, 'x': TokenType.ID}",
            "SINGLE_TOKENS = {'$': load()}",
            "SINGLE_TOKENS = {\n    **load(), '$': TokenType.ID\n}",
            "SINGLE_TOKENS = {**tokens.Tokenizer.SINGLE_TOKENS, '$': TokenType.ID}",
        ] {
            assert!(
                anchor_file_secret("parser.py", &format!("token = self._curr\n{binding}")),
                "{binding}"
            );
        }
    }

    #[test]
    fn forwarding_requires_the_same_unshadowed_parameter_in_the_function_body() {
        for source in [
            "def f(skip_token: bool, other=parse(skip_token=skip_token)): pass",
            "def f(skip_token: bool): return [parse(skip_token=skip_token) for skip_token in flags]",
            "def f(skip_token: bool): return (parse(skip_token=skip_token) for flag in flags)",
            "def f(skip_token: bool = False): skip_token = False; return parse(skip_token=skip_token)",
            "def f(alias_tokens: list[TokenType]):\n    for alias_tokens in rows:\n        parse(alias_tokens=alias_tokens)",
            "def f(skip_token: bool, skip_token): return parse(skip_token=skip_token)",
            "def f(skip_token: bool): \u{ff53}kip_token = False; return parse(skip_token=skip_token)",
        ] {
            assert!(anchor_file_secret("parser.py", source), "{source}");
        }
    }

    #[test]
    fn a_parser_reference_never_exempts_other_keys_or_partial_expressions() {
        for other in [
            "password = self._curr",
            "access_token = self._curr",
            "self.token = self._curr",
            "token = self._curr.secret",
            "token = self._curr or 'DemoValue7'",
            "token = self._curr, 'DemoValue7'",
            "token = os.getenv('FIELD', 'DemoValue7')",
            "token = (\n    'DemoValue7'\n)",
            "token: TokenType = DemoValue7",
            "def f(token: TokenType = load()): pass",
            "def f(token: 'TokenType'): pass",
            "def f(tokens: list[TokenType] = ['DemoValue7']): pass",
            "tokens = {TokenType.NAME,\n    'DemoValue7'}",
            "tokens = parser.Parser.ID_TOKENS | {other.NAME}",
            "parse(alias_tokens=alias_tokens)",
            "def f(access_token: bool): return parse(access_token=access_token)",
            "def f(skip_token: bool = load()): return parse(skip_token=skip_token)",
            "parse(token=token_value)",
            "s = f'{parse(token=self._curr)}'",
            "s = '''\ntoken = self._curr\n'''",
            "# token = self._curr",
            "if :",
        ] {
            for source in [
                format!("π = 1; token = self._curr\r\n{other}"),
                format!("{other}\ntoken = self._curr"),
            ] {
                assert!(anchor_file_secret("parser.py", &source), "{source}");
            }
        }
    }

    #[test]
    fn a_parser_reference_cannot_hide_literals_in_other_python_bindings() {
        for binding in [
            "if (password := 'DemoValue7'): pass",
            "auth['access_token'] += 'DemoValue7'",
            "token += os.getenv('FIELD', 'DemoValue7')",
            "config = {'password': load('DemoValue7')}",
            "config = {'api_key': ('DemoValue7' if flag else '')}",
            "config = {token: self._curr}",
            "for password in ['DemoValue7']: pass",
            "items = [i for password in ['DemoValue7']]",
            r#"message = f"{(password := 'DemoValue7')}""#,
            r#"message = f"{parse(token=os.getenv('FIELD', 'DemoValue7'))}""#,
            r#"message = f"{ {'password': load('DemoValue7')} }""#,
        ] {
            let source = format!("token = self._curr\n{binding}");
            assert!(anchor_file_secret("parser.py", &source), "{binding}");
        }
    }

    #[test]
    fn a_second_detector_can_still_refuse_the_same_line() {
        for marker in [
            "token = 'DemoValue7'",
            "db_password = 'DemoValue7'",
            "# token = self._prev",
            "s = 'https://reader:demo@example.invalid/'",
            "# https://docs.example.invalid/reference/Example-Documentation-Title-Syntax-Guide/April-2026/Database-Access-Examples",
            "s = '-----BEGIN PRIVATE KEY-----'",
            "s = 'npm_abcdefghijklmnop'",
            "s = 'dGhpcyBpcyBhIHN5bnRoZXRpYyB0ZXN0IGZpeHR1cmU='",
            "# dGhp cyBp cyBh IHNl Y3Jl dCBi bG9i IHRo YXQg aXMg bG9u Zw==",
        ] {
            for code in [
                format!("token = self._curr; {marker}"),
                format!("{POOL}; {marker}"),
                format!("{marker}\n{POOL}"),
            ] {
                assert!(anchor_file_secret("parser.py", &code), "{marker}");
            }
        }
    }

    #[test]
    fn only_suspect_files_need_to_fit_the_syntax_budget() {
        let padding = "#\n".repeat(super::MAX_BYTES / 2);
        assert!(!anchor_file_secret("large.py", &padding));
        assert!(anchor_file_secret(
            "large.py",
            &(padding + "token = self._curr")
        ));
        assert!(anchor_file_secret(
            "many.py",
            &"token = self._curr\n".repeat(129)
        ));
        let depth = super::MAX_DEPTH + 1;
        let deep = format!(
            "token = self._curr\nx = {}0{}",
            "(".repeat(depth),
            ")".repeat(depth)
        );
        assert!(anchor_file_secret("deep.py", &deep));
    }
}
