const MAX_CALL_BYTES: usize = 16 * 1024;

pub(super) fn secret_default(text: &str) -> bool {
    text.match_indices("getenv").any(|(i, name)| {
        let after = &text[i + name.len()..];
        let end = after.floor_char_boundary(MAX_CALL_BYTES);
        check_call(&text[..i], &after[..end]) == Some(true)
    })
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
