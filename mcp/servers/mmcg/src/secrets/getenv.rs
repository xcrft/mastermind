mod python;

const MAX_CALL_BYTES: usize = 16 * 1024;

pub(super) fn secret_default(text: &str) -> bool {
    if !text.contains("getenv") {
        return false;
    }
    text.match_indices("getenv").any(|(i, name)| {
        let after = &text[i + name.len()..];
        let end = after.floor_char_boundary(MAX_CALL_BYTES);
        check_call(&text[..i], &after[..end]) == Some(true)
    }) || python::secret_default(text)
}

fn check_call(before: &str, after: &str) -> Option<bool> {
    let before = before
        .trim_end()
        .strip_suffix('.')?
        .trim_end()
        .strip_suffix("os")?;
    if before.ends_with(identifier) || before.ends_with('.') {
        return None;
    }
    let args = trivia(after.trim_start().strip_prefix('(')?);
    let reversed = keyword(args, "default");
    let (first, rest) = argument(reversed.or_else(|| keyword(args, "key")).unwrap_or(args))?;
    let second = trivia(trivia(rest).strip_prefix(',')?);
    let second = if reversed.is_some() {
        keyword(second, "key")?
    } else {
        keyword(second, "default").unwrap_or(second)
    };
    let (last, rest) = argument(second)?;
    let end = trivia(rest);
    let after_call = end
        .strip_prefix(',')
        .map(trivia)
        .unwrap_or(end)
        .strip_prefix(')')?;
    let (key, fallback) = if reversed.is_some() {
        (last, first)
    } else {
        (first, last)
    };
    Some(
        !fallback?.is_empty()
            && (key.is_some_and(sensitive) || sensitive_target(before, after_call)),
    )
}

fn trivia(mut text: &str) -> &str {
    text = text.trim_start();
    while text.starts_with('#') {
        text = text
            .split_once('\n')
            .map_or("", |(_, tail)| tail.trim_start());
    }
    text
}

fn keyword<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    Some(trivia(trivia(text.strip_prefix(name)?).strip_prefix('=')?))
}

fn argument(mut text: &str) -> Option<(Option<&str>, &str)> {
    let mut depth = 0;
    while let Some(inner) = text.strip_prefix('(') {
        text = trivia(inner);
        depth += 1;
    }
    let (value, mut rest) = atom(text)?;
    for _ in 0..depth {
        rest = trivia(rest).strip_prefix(')')?;
    }
    Some((value, rest))
}

fn atom(text: &str) -> Option<(Option<&str>, &str)> {
    let literal = text
        .strip_prefix(['r', 'R', 'u', 'U', 'b', 'B'])
        .unwrap_or(text);
    let Some(quote) = literal.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
        let tail = text.trim_start_matches(identifier);
        return (tail.len() < text.len()).then_some((None, tail));
    };
    let delimiter = if literal.starts_with("'''") || literal.starts_with("\"\"\"") {
        &literal[..3]
    } else {
        &literal[..1]
    };
    let value = &literal[delimiter.len()..];
    let mut chars = value.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next()?;
            }
            '\n' | '\r' if delimiter.len() == 1 => return None,
            c if c == quote && value[i..].starts_with(delimiter) => {
                return Some((Some(&value[..i]), &value[i + delimiter.len()..]))
            }
            _ => {}
        }
    }
    None
}

fn identifier(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

fn sensitive_target(mut before: &str, mut after: &str) -> bool {
    while let Some(outer) = before.trim_end().strip_suffix('(') {
        let Some(rest) = trivia(after).strip_prefix(')') else {
            return false;
        };
        before = outer;
        after = rest;
    }
    let Some(lhs) = before.trim_end().strip_suffix('=') else {
        return false;
    };
    let lhs = lhs.trim_end().trim_end_matches([':', '+']).trim_end();
    let binding = lhs
        .rsplit(['\n', '\r', ';', '(', ',', '=', '`'])
        .next()
        .unwrap_or_default();
    if let Some((head, _)) = binding.rsplit_once(':') {
        let target = head.rsplit(':').next().unwrap_or_default().trim();
        let assignment = target.split('.').all(|part| {
            let part = part.trim();
            !part.is_empty() && part.chars().all(identifier)
        });
        if assignment && !matches!(target, "else" | "try" | "except" | "finally") {
            let prose_label = target.starts_with(char::is_uppercase)
                && target.contains(char::is_lowercase)
                && !target.contains('.');
            return sensitive(last_name(target)) || (prose_label && sensitive(last_name(binding)));
        }
    }
    sensitive(last_name(binding))
}

fn last_name(text: &str) -> &str {
    let text = text.trim_end();
    &text[text.trim_end_matches(identifier).len()..]
}

fn sensitive(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace(['_', '-'], " ");
    super::SECRET_KEYS.iter().any(|key| {
        name.strip_suffix(key)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with(' '))
    })
}

#[cfg(test)]
mod tests {
    use crate::secrets::{anchor_file_secret, secret_like};

    #[test]
    fn imports_and_assignments_identify_the_lookup_within_their_scope() {
        for source in [
            "from os import getenv\ngetenv('TOKEN', 'example')",
            "from os import (path, getenv as read,)\ndef f(): return read(default='x', key='PASSWORD')",
            "import sys, os as system\nread = system.getenv\nfetch = read\nfetch('TOKEN', 'x')",
            "read = os.getenv\nself.token: str = (read(name(), default='x'))",
            "def f():\n    import os as env\n    return env.getenv('API_KEY', 'x')",
            "from os import getenv as read\ndef f(read): pass\nread('TOKEN', 'x')",
            "from os import getenv as read\nfor read in read('TOKEN', 'example'): pass",
            "from os import getenv as read\nclient(token=read('FIELD', 'example'))",
            "from os import getenv as read\ndef f(token: str = read('FIELD','example')): pass",
            "from os import getenv as read\ntoken = read('FIELD', 'example') if ready else None",
            "import os\nimport os.path\nread = os.getenv\nread('API_KEY', 'a' + 'b')",
            "from os import getenv as read\nread: object\nread('API_KEY', 'a' + 'b')",
            "import os as env\n(env).getenv('TOKEN', 'a' + 'b')",
            "import os as env\nenv: object\nread = (env).getenv\nread('TOKEN', 'example')",
            "first = second = os.getenv\nfirst('TOKEN', 'example')",
            "from os import getenv as read\n(token) = read('FIELD', 'a' + 'b')",
            "from os import getenv as read\ntoken = mode = read('FIELD', 'a' + 'b')",
            "Example: import os as env; env.getenv('PASSWORD', 'x')",
        ] {
            assert!(secret_like(source), "{source}");
        }
    }

    #[test]
    fn unrelated_or_shadowed_names_do_not_count_as_getenv() {
        for code in [
            "from .os import getenv as read\nread('PASSWORD', 'example')",
            "from fake.os import getenv as read\nread('PASSWORD', 'example')",
            "read = other.getenv\nread('PASSWORD', 'example')",
            "# from os import getenv as read\nread('PASSWORD', 'example')",
            "s = 'from os import getenv as read'\nread('PASSWORD', 'example')",
            "def f():\n    from os import getenv as read\nread('PASSWORD', 'example')",
            "from os import getenv as read\nread = other\nread('PASSWORD', 'example')",
            "from os import getenv as read\nfrom other import read\nread('PASSWORD', 'example')",
            "from os import getenv as read\ndef read(k, v): return v\nread('PASSWORD', 'example')",
            "from os import getenv as read\ndef f(read: Handler):\n    return read('PASSWORD', 'example')",
            "from os import getenv as read\ndef f():\n    read = other\n    return read('PASSWORD', 'example')",
            "from os import getenv as read\nx = lambda read: read('TOKEN', 'example')",
            "from os import getenv as read\nfor read in readers: read('PASSWORD', 'example')",
            "import os.path as path\npath.getenv('TOKEN', 'a' + 'b')",
            "from os import getenv as read\nread: object = other\nread('TOKEN', 'example')",
            "import other as env\n(env).getenv('TOKEN', 'example')",
            "first = second = other.getenv\nfirst('TOKEN', 'example')",
            "from os import getenv as read\n(mode) = read('FIELD', 'a' + 'b')",
            "import os as env\nenv = other\nenv.getenv('PASSWORD', 'example')",
        ] {
            assert!(!secret_like(code), "{code}");
        }
    }

    #[test]
    fn replacing_getenv_preserves_references_captured_before_the_change() {
        let setup = "import os as env\nread = env.getenv\nenv.getenv = other";
        assert!(secret_like(&format!("{setup}\nread('API_KEY', 'a' + 'b')")));
        assert!(!secret_like(&format!(
            "{setup}\nenv.getenv('API_KEY', 'a' + 'b')"
        )));
    }

    #[test]
    fn inline_code_can_parse_as_python_even_inside_markdown() {
        let span = "`from os import getenv as read; read('TOKEN', 'a' + 'b')`";
        for prefix in ["- ", "# Read config\n\n"] {
            let text = format!("{prefix}{span}");
            assert!(anchor_file_secret("guide.md", &text));
            assert!(!anchor_file_secret(
                "guide.md",
                &text.replace("TOKEN", "MODE")
            ));
        }
        assert!(!secret_like(&format!("# {span}")));
        assert!(!secret_like(&format!("message = \"{span}\"")));
    }

    #[test]
    fn literal_expressions_can_supply_a_credential_name_or_default() {
        for source in [
            "os.getenv(default='a'+('b'+'c'), key=('API_' + 'KEY'))",
            "os.getenv('DEPLOY_' 'TOKEN', # default\n 'a' 'b')",
            "os.getenv('PASSWORD', f'Example{7}')",
            r#"os.getenv(f"API_{'KEY'}", 'example')"#,
            "os.getenv('API_{}'.format('KEY'), 'example')",
            "os.getenv('API_%s' % 'KEY', 'example')",
            "os.getenv('PASSWORD', 'Value{}'.format(7))",
            "os.getenv('PASSWORD', 'Value%s' % 7)",
            "os.getenv('PASSWORD', fallback if flag else 'example')",
            "os.getenv('PASSWORD', 'example' if flag else None)",
            "os.getenv('PASSWORD', fallback or 'example')",
            "token = os.getenv('FIELD') or 'a' + 'b'",
            "Use `os.getenv('PASSWORD', 'a' + 'b')` here.",
            "Use os.getenv('PASSWORD', 'a' + 'b') here.",
        ] {
            assert!(secret_like(source), "{source}");
        }
    }

    #[test]
    fn only_a_mapping_value_or_a_written_item_inherits_its_credential_key() {
        for source in [
            "{'password': os.getenv('FIELD', 'sample') if enabled else None}",
            "{'api_' + 'key': (os.getenv('FIELD') or 'sample')}",
            "settings['db']['token'] = os.getenv('FIELD', 'sample')",
            "from os import getenv as read; cfg['db_password']: str = read(key='X', default='a'+'b')",
            "Use `from os import getenv as read; d = {'token': read('X', 'sample')}` here.",
        ] {
            assert!(super::secret_default(source), "{source}");
        }
        for source in [
            "{os.getenv('FIELD', 'sample'): 'password'}",
            "{'password': None, 'mode': os.getenv('FIELD', 'sample')}",
            "{'token': wrap(os.getenv('FIELD', 'sample'))}",
            "{'token': (os.getenv('FIELD', 'sample'),)}",
            "{'token': a if os.getenv('FIELD', 'sample') else b}",
            "{'token': os.getenv('FIELD', '')}",
            "cfg[os.getenv('FIELD', 'sample')]['password'] = other",
            "cfg['token']['mode'] = os.getenv('FIELD', 'sample')",
            "cfg['token', 0] = os.getenv('FIELD', 'sample')",
            "cfg['token',] = os.getenv('FIELD', 'sample')",
            "cfg['token'].mode = os.getenv('FIELD', 'sample')",
            "cfg['password'], mode = a, os.getenv('FIELD', 'sample')",
            "cfg['password'] = os.getenv('FIELD')",
            "cfg['token_count'] = os.getenv('FIELD', 'sample')",
        ] {
            assert!(!super::secret_default(source), "{source}");
        }
    }

    #[test]
    fn local_strings_supply_the_name_and_nonempty_fallback_of_one_lookup() {
        for source in [
            "key = 'API_' + 'KEY'\nvalue = 'sample'\nx = os.getenv((key), value)",
            "from os import getenv as read; name = 'PASSWORD'; read(name, 'sample')",
            "def f():\n    default: str = 'sample'\n    return os.getenv('TOKEN', default=default)",
            "key = 'TOKEN'\nkey: str\n# test\nπ = os.getenv(key, 'sample')",
            "value = 'sample'\nx = os.getenv('TOKEN') or value",
            "name = 'TOKEN'\nd = {k: os.getenv(name, 'sample') for k in items}",
            "name = 'TOKEN'\nif (x := os.getenv(name, 'sample')): pass",
        ] {
            assert!(super::secret_default(source), "{source}");
        }
    }

    #[test]
    fn local_strings_do_not_cross_rebindings_scopes_or_independent_calls() {
        for body in [
            "key = other\nos.getenv(key, 'sample')",
            "key += '_COUNT'\nos.getenv(key, 'sample')",
            "key, x = values\nos.getenv(key, 'sample')",
            "from stuff import *\nos.getenv(key, 'sample')",
            "x = [(key := other) for other in values]\nos.getenv(key, 'sample')",
            "del key\nos.getenv(key, 'sample')",
            "from other import key\nos.getenv(key, 'sample')",
            "if check:\n    key = other\nos.getenv(key, 'sample')",
            "def f(): return os.getenv(key, 'sample')",
            "f = lambda key: os.getenv(key, 'sample')",
            "[os.getenv(key, 'sample') for key in ks]",
            "x = (key := other, os.getenv(key, 'sample'))",
            "os.getenv('TOKEN', (key := None)) or key",
            "os.getenv(default=(key := other), key=key) or 'sample'",
            "os.getenv(key); os.getenv('OTHER', 'sample')",
            "os.getenv(key, os.getenv('FIELD', 'sample'))",
            "value = ''\nos.getenv(key, value)",
            "value = read_settings()\nos.getenv(key, value)",
            "alias = key\nos.getenv(alias, 'sample')",
            "from os import getenv as read\nread = fake\nread(key, 'sample')",
        ] {
            let source = format!("key = 'TOKEN'\n{body}");
            assert!(!super::secret_default(&source), "{source}");
        }
        assert!(!super::secret_default(
            "if check:\n    key = 'TOKEN'\nos.getenv(key, 'sample')"
        ));
    }

    #[test]
    fn assignment_targets_see_the_rhs_and_earlier_writes_in_order() {
        for body in [
            "cfg[os.getenv(key, 'sample')] = (key := 'PUBLIC')",
            "cfg[os.getenv('API_KEY', key)] = (key := '')",
            "key = cfg[os.getenv(key, 'sample')] = 'PUBLIC'",
            "key, cfg[os.getenv(key, 'sample')] = 'PUBLIC', 123",
            "[x, (key, cfg[os.getenv(key, 'sample')])] = values",
        ] {
            assert!(
                !super::secret_default(&format!("key = 'TOKEN'\n{body}")),
                "{body}"
            );
        }
        for body in [
            "cfg[os.getenv(key, 'sample')] = 123",
            "cfg[os.getenv(key, 'sample')], key = 123, 'PUBLIC'",
            "cfg[os.getenv(key, 'sample')] += (key := 'PUBLIC')",
            "read = os.getenv\ncfg[read(key, 'sample')] = 123",
        ] {
            assert!(
                super::secret_default(&format!("key = 'TOKEN'\n{body}")),
                "{body}"
            );
        }
    }

    #[test]
    fn comprehension_targets_shadow_local_strings_only_inside_the_comprehension() {
        for expression in [
            "[None for key in []]",
            "{None for key in []}",
            "{v: key for v, key in []}",
            "(None for key in [])",
            "[(x, y) for key in [] for y in []]",
        ] {
            let source = format!("key = 'TOKEN'\ng = {expression}\nos.getenv(key, 'sample')");
            assert!(super::secret_default(&source), "{expression}");
        }
    }

    #[test]
    fn only_immediate_comprehension_reads_use_visible_local_strings() {
        for body in [
            "g = (os.getenv(key, 'sample') for x in xs)\nkey = 'PUBLIC'\nlist(g)",
            "g = (x for x in xs if os.getenv(key, 'sample'))",
            "g = (y for x in xs for y in os.getenv(key, 'sample'))",
            "key = 'PUBLIC'\nclass C:\n    key = 'TOKEN'\n    xs = [os.getenv(key, 'sample') for x in xs]",
            "xs = [None for key in xs if os.getenv(key, 'sample')]",
        ] {
            assert!(!super::secret_default(&format!("key = 'TOKEN'\n{body}")), "{body}");
        }
        for body in [
            "g = (key for key in os.getenv(key, 'sample'))",
            "class C:\n    key = 'TOKEN'\n    xs = [x for x in os.getenv(key, 'sample')]",
            "xs = [x for x in xs if os.getenv(key, 'sample')]",
        ] {
            assert!(
                super::secret_default(&format!("key = 'TOKEN'\n{body}")),
                "{body}"
            );
        }
    }

    #[test]
    fn deferred_writes_can_replace_later_local_assignments() {
        for source in [
            "g = ((key := 'MODE') for x in xs)\nkey = 'TOKEN'\nnext(g)\nos.getenv(key, 'sample')",
            "g = ((value := '') for x in xs)\nvalue = 'sample'\nlist(g)\nos.getenv('TOKEN', value)",
            "g = (x for x in xs if (key := 'MODE'))\nkey = 'TOKEN'\nnext(g)\nos.getenv(key, 'sample')",
            "gs = [((k := 'MODE') for x in xs) for _ in ys]\nk = 'TOKEN'\nnext(gs[0])\nos.getenv(k, 'sample')",
            "if enabled: g = ((k := 'MODE') for x in xs)\nk = 'TOKEN'\nconsume(g)\nos.getenv(k, 'sample')",
        ] {
            assert!(!super::secret_default(source), "{source}");
        }
        for source in [
            "g = ((k := 'MODE') for x in xs)\nname = 'TOKEN'\nnext(g)\nos.getenv(name, 'sample')",
            "xs = [(k := 'MODE') for x in xs]\nk = 'TOKEN'\nos.getenv(k, 'sample')",
            "def f(): return ((k := 'MODE') for x in xs)\nk = 'TOKEN'\nlist(f())\nos.getenv(k, 'sample')",
            "g = ((lambda: (k := 'MODE')) for x in xs)\nk = 'TOKEN'\nnext(g)()\nos.getenv(k, 'sample')",
        ] {
            assert!(super::secret_default(source), "{source}");
        }
    }

    #[test]
    fn deferred_write_overflow_disables_only_local_string_evidence() {
        let mut source = (0..257)
            .map(|n| format!("g{n} = ((k{n} := 'MODE') for x in xs)\n"))
            .collect::<String>();
        source.push_str("k256 = 'TOKEN'\nnext(g256)\nos.getenv(k256, 'sample')\n");
        assert!(!super::secret_default(&source));
        for lookup in [
            "os.getenv('TOKEN', 'sample')",
            "read = os.getenv\nread('TOKEN', 'sample')",
            "cfg['token'] = os.getenv('FIELD', 'sample')",
        ] {
            assert!(
                super::secret_default(&format!("{source}{lookup}")),
                "{lookup}"
            );
        }
    }

    #[test]
    fn oversized_external_literals_do_not_disable_later_direct_checks() {
        let value = " ".repeat(super::MAX_CALL_BYTES);
        for source in [
            format!("value = '{value}'\nos.getenv('TOKEN', value)"),
            format!("cfg['{value}TOKEN'] = os.getenv('FIELD', 'sample')"),
        ] {
            assert!(!super::secret_default(&source));
            assert!(super::secret_default(&format!(
                "{source}\nos.getenv('TOKEN', 'sample')"
            )));
        }
    }

    #[test]
    fn dynamic_values_and_unrelated_literals_stay_separate() {
        for source in [
            "read('PASSWORD', f'{value}')",
            r#"read('PASSWORD', f"{''}")"#,
            "read('PASSWORD', '{}'.format(''))",
            "read('PASSWORD', '%s' % '')",
            "[read('TOKEN','example') for read in readers]",
            "token = yes if read('FIELD', 'example') else no",
            "read('PASSWORD', '{}'.format(value))",
            "read('PASSWORD', '%s' % value)",
            "read('PASSWORD', '' + '')",
            "read('PASSWORD', a if mode == 'test' else b)",
            "read('PASSWORD', other('MODE', 'debug'))",
            "read('PASSWORD') or read('MODE', 'debug')",
            "read('TOKEN'); read('MODE', 'value')",
            "read('TOKEN' + '_COUNT', 'a' + 'b')",
            "other.read('PASSWORD', 'example')",
            "# read('PASSWORD', 'example')",
        ] {
            assert!(
                !secret_like(&format!("from os import getenv as read\n{source}")),
                "{source}"
            );
        }
    }

    #[test]
    fn deep_syntax_cannot_hide_a_later_alias_or_disable_a_direct_match() {
        let deep = format!("x = {}0{}", "(".repeat(96), ")".repeat(96));
        assert!(secret_like(&format!(
            "{deep}\nfrom os import getenv as read\nread('TOKEN', 'a' + 'b')"
        )));
        assert!(secret_like(&format!(
            "{deep}\nos.getenv('PASSWORD', 'example')"
        )));
    }

    #[test]
    fn a_late_lookup_survives_unrelated_syntax_errors_and_long_comments() {
        let source = format!(
            "if :\nfrom os import getenv as read\n#{}\nread('TOKEN', 'a' + 'b')",
            " ".repeat(513 * 1024)
        );
        assert!(anchor_file_secret("config.py", &source));
        assert!(!anchor_file_secret(
            "config.py",
            &source.replace("TOKEN", "MODE")
        ));
    }

    #[test]
    fn either_the_destination_or_the_literal_key_can_identify_a_credential() {
        for source in [
            "π = 3; self.token = os.getenv('FIELD', 'x')",
            "Check config. os.getenv('PASSWORD', 'DemoValue7')",
            "# Read here.\nos.getenv('API_KEY', '''Demo\nValue7''')",
            "access_token: str = os.getenv('FIELD', default = 'plainletters')",
            "token: str | None = os.getenv('FIELD', 'DemoValue7')",
            "if active: TOKEN = os.getenv('FIELD', 'DemoValue7')",
            "if active: pass\nelse: token = os.getenv('FIELD', 'DemoValue7')",
            "Example: API_KEY = os.getenv('FIELD', 'DemoValue7')",
            "self.token: str = ((os.getenv('FIELD', 'DemoValue7')))",
            "x = os.getenv(('API_KEY'), default=(( # fallback\n 'DemoValue7')))",
            "x = os . getenv (key='DB_PASSWORD', default='DemoValue7')",
            "x = os.getenv(default='DemoValue7', key='PRIVATE_KEY')",
            r#"fetch(os.getenv("API_KEY", "a\",b)"))"#,
            "x = os.getenv('MODE', 'debug'); y = os.getenv('SECRET', 'value')",
            "x = os.getenv(\r\n 'ACCESS_KEY', # default follows\r\n 'value',\r\n)",
        ] {
            assert!(secret_like(source), "{source}");
            assert!(anchor_file_secret("config.py", source), "{source}");
            assert!(anchor_file_secret("manual.md", source), "{source}");
        }
    }

    #[test]
    fn the_literal_default_must_belong_to_the_same_direct_lookup() {
        for source in [
            "token = os.getenv('FIELD')",
            "token = os.getenv('FIELD', None)",
            "token = os.getenv('FIELD', '')",
            "token = os.getenv('FIELD', fallback)",
            "v = os.getenv('API_KEY', default='')",
            "v = os.getenv('API_KEY', default=fallback)",
            "x = os.getenv('TOKEN', os.getenv('OTHER', 'ordinary'))",
            "x = os.getenv('TOKEN', # 'quoted' \n None)",
            "token = os.getenv('FIELD'); y = os.getenv('MODE', 'debug')",
            "x = os.getenv('MODE', 'debug')\ny = os.getenv('API_KEY')",
            "x = os.getenv('PASSWORD', None); other('x', 'value')",
            "x = cosmos.getenv('TOKEN', 'ordinary')",
            "x = other.os.getenv('TOKEN', 'ordinary')",
            "x = os.getenv_extra('TOKEN', 'ordinary')",
            "x = os.getenv('TOKEN_COUNT', '128')",
            "max_tokens = os.getenv('TOKENIZER', 'ordinary')",
            "mode: Token = os.getenv('FIELD', 'ordinary')",
            "mode: token = os.getenv('MODE', 'debug')",
            "if token: mode = os.getenv('MODE', 'debug')",
            "if self.token: mode = (os.getenv('MODE', 'debug'))",
            "x = os.getenv('TOKEN', ('ordinary',))",
            "x = os.getenv('TOKEN', ('ordinary' + suffix))",
            "token = (os.getenv('MODE', 'debug'),)",
            "token: str; mode = os.getenv('FIELD', 'ordinary')",
            "def f(token: str, mode=os.getenv('FIELD', 'ordinary')): pass",
            "x = os.getenv('SECRETARY', 'ordinary')",
        ] {
            assert!(!secret_like(source), "{source}");
            assert!(!anchor_file_secret("config.py", source), "{source}");
        }
    }

    #[test]
    fn bounded_lookahead_needs_a_complete_call_and_keeps_scanning_after_unicode() {
        let args = "('PASSWORD', 'π')";
        let padding = " ".repeat(super::MAX_CALL_BYTES - args.len());
        assert!(secret_like(&format!("os.getenv{padding}{args}")));
        assert!(!secret_like(&format!("os.getenv{padding} {args}")));
        let split = " ".repeat(super::MAX_CALL_BYTES - 1);
        assert!(secret_like(&format!("os.getenv{split}π\nos.getenv{args}")));
    }

    #[test]
    fn safe_lookups_neither_trigger_parser_checks_nor_override_other_refusals() {
        let safe = "x = os.getenv('API_KEY')";
        assert!(!anchor_file_secret("config.py", &format!("{safe}\nif :")));
        assert!(anchor_file_secret(
            "config.py",
            &format!("{safe}\ntoken = 'DemoValue7'")
        ));
        assert!(anchor_file_secret(
            "config.py",
            "token = self._curr\nx = os.getenv('PASSWORD', 'DemoValue7')"
        ));
    }
}
