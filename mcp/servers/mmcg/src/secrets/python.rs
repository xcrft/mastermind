use super::{Candidate, Hit};
use std::ops::{ControlFlow, Range};
use tree_sitter::{Node, ParseOptions, Parser};

const MAX_BYTES: usize = 512 * 1024;
const MAX_DEPTH: usize = 64;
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
    !root.has_error()
        && root.descendant_count() <= 100_000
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
        // A call can hide a literal after the first word the prose detector sees.
        if let Some(rhs) = value.filter(|v| source[v.byte_range()].contains(['\'', '"'])) {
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
        || owner.descendant_count() > 2_048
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
