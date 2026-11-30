//! One test for secret-looking text, used wherever engram text is read,
//! written or served. A match withholds the whole entry. Nothing is rewritten,
//! so a partly redacted lesson can never be served as if it were complete.

/// Key words whose value after `:` or `=` is treated as a credential.
const SECRET_KEYS: [&str; 7] = [
    "token", "secret", "password", "passwd", "apikey", "api_key", "api-key",
];
/// Shortest run of base64 characters treated as an encoded blob.
const BASE64_RUN: usize = 40;

/// Known key prefixes and PEM armour (`-----BEGIN`) come from the transcript
/// miner's markers, and documentation credentials from the indexer's test.
/// The rest are checks lesson text needs on top of those.
pub(crate) fn secret_like(text: &str) -> bool {
    crate::miner::feedback::looks_secret(text)
        || crate::indexer::secret_like_documentation(text)
        || text
            .lines()
            .any(|line| key_value_secret(line) || url_credentials(line) || base64_blob(line))
}

/// `token: value`, `password = value` and the like, wherever they appear in
/// prose. A placeholder such as `<token>` or `${TOKEN}` is not a value.
fn key_value_secret(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    for key in SECRET_KEYS {
        for (index, _) in lower.match_indices(key) {
            let starts_word = lower[..index]
                .chars()
                .next_back()
                .is_none_or(|previous| !previous.is_ascii_alphanumeric());
            if !starts_word {
                continue;
            }
            let rest = lower[index + key.len()..].trim_start_matches(['"', '\'', '`', '*']);
            let rest = rest.trim_start();
            let Some(value) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) else {
                continue;
            };
            let value = value.trim_start().trim_start_matches(['"', '\'', '`']);
            let end = value
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ',' | ';'))
                .unwrap_or(value.len());
            let value = &value[..end];
            if value.chars().count() >= 6 && !crate::indexer::placeholder_documentation_value(value)
            {
                return true;
            }
        }
    }
    false
}

/// `scheme://user:password@host`. A bare `user@host` carries no password.
fn url_credentials(line: &str) -> bool {
    line.match_indices("://").any(|(index, _)| {
        let rest = &line[index + 3..];
        let authority = rest
            .split(|c: char| c == '/' || c.is_whitespace() || matches!(c, '`' | '"' | '\''))
            .next()
            .unwrap_or("");
        authority.rsplit_once('@').is_some_and(|(userinfo, _)| {
            userinfo
                .split_once(':')
                .is_some_and(|(_, password)| !password.is_empty())
        })
    })
}

/// A long run of base64 characters with upper case, lower case and digits.
/// Lower-case hex digests and ordinary paths, with a `/` every few
/// characters, do not qualify.
fn base64_blob(line: &str) -> bool {
    let is_base64 = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_');
    line.split(|c: char| !is_base64(c)).any(|run| {
        let len = run.len();
        len >= BASE64_RUN
            && run.bytes().any(|b| b.is_ascii_uppercase())
            && run.bytes().any(|b| b.is_ascii_lowercase())
            && run.bytes().any(|b| b.is_ascii_digit())
            && run.bytes().filter(|b| *b == b'/').count() * 20 <= len
    })
}

#[cfg(test)]
mod tests {
    use super::secret_like;

    #[test]
    fn credentials_in_prose_urls_blobs_and_pem_are_secret() {
        for text in [
            "Use token: 9f8e7d6c5b4a for the mirror",
            "the deploy password = hunter2hunter2",
            "Clone https://deploy:s3cretpass@git.example.com/repo.git",
            "Payload dGhpcyBpcyBhIHNlY3JldCBibG9iIHRoYXQgaXMgbG9uZw==1A",
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
        ] {
            assert!(secret_like(text), "{text}");
        }
    }

    #[test]
    fn ordinary_lesson_text_is_not_secret() {
        for text in [
            "Rotate the token when the CI job fails.",
            "token: <token>",
            "password: ${DB_PASSWORD}",
            "Fetch from https://git.example.com/repo.git or ssh://git@example.com/repo",
            "Anchor src/engram/review.rs#L10-L24@0123456789abcdef",
            "Accepted hash 6765b2366bac1fc8a18ad7cc5ff4fd716a3560c70123456789abcdef01234567",
            "mcp/servers/mmcg/src/engram/review/tests.rs/AnotherDir1/More2/Files3",
            "Keep the tokenizer stable: it splits on whitespace",
        ] {
            assert!(!secret_like(text), "{text}");
        }
    }
}
