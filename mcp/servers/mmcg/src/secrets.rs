//! One test for secret-looking text, used wherever engram text is read,
//! written or served, and on `query history` excerpts. A match withholds the
//! whole engram entry, or the whole excerpt line in history.

mod getenv;
mod python;

use std::ops::Range;

/// Key words whose value after `:`, `=` or `is` is treated as a credential.
const SECRET_KEYS: [&str; 12] = [
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "apikey",
    "api_key",
    "api-key",
    "api key",
    "access key",
    "secret key",
    "private key",
];
/// Words that describe a credential instead of being one, as in "the token is
/// invalid" or "password: required".
const DESCRIPTIONS: [&str; 24] = [
    "required",
    "optional",
    "missing",
    "empty",
    "invalid",
    "expired",
    "wrong",
    "incorrect",
    "correct",
    "changed",
    "rotated",
    "revoked",
    "stored",
    "hashed",
    "masked",
    "redacted",
    "hidden",
    "unknown",
    "unset",
    "set",
    "none",
    "null",
    "secret",
    "sensitive",
];
/// Token prefixes on top of the transcript miner's markers.
const TOKEN_PREFIXES: [&str; 4] = ["npm_", "pypi-", "hf_", "dop_v1_"];
/// Shortest run of base64 characters treated as an encoded blob.
const BASE64_RUN: usize = 40;
const ORDERED_ALPHABET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

enum Candidate {
    TokenKey,
    ApiKey,
    Alphabet,
}

type Hit = (Candidate, Range<usize>);

/// Known key prefixes and PEM armour (`-----BEGIN`) come from the transcript
/// miner's markers, and private keys, AWS keys and bearer headers from the
/// indexer.
/// The rest are checks lesson and history text needs on top of those.
pub(crate) fn secret_like(text: &str) -> bool {
    getenv::secret_default(text) || secret_like_except(text, |_, _| false)
}

pub(crate) fn anchor_file_secret(path: &str, text: &str) -> bool {
    if getenv::secret_default(text) {
        return true;
    }
    if !path.ends_with(".py") {
        return text
            .lines()
            .any(|line| secret_like_except(line, |_, _| false));
    }

    let mut hits = Vec::new();
    for line in text.lines() {
        let offset = line.as_ptr().addr() - text.as_ptr().addr();
        if secret_like_except(line, |kind, range| {
            if hits.len() == 128 {
                return false;
            }
            hits.push((kind, offset + range.start..offset + range.end));
            true
        }) {
            return true;
        }
    }
    hits.sort_unstable_by_key(|(_, range)| range.start);
    !hits.is_empty() && !python::parser_references(text, &hits)
}

fn secret_like_except(text: &str, mut defer: impl FnMut(Candidate, Range<usize>) -> bool) -> bool {
    crate::miner::feedback::looks_secret(text)
        || crate::indexer::credential_material_like(text)
        || text.lines().any(|line| {
            key_value_secret(line, &mut defer)
                || url_credentials(line)
                || token_prefix(line)
                || pem_armour(line)
                || base64_blob(line, |run| defer(Candidate::Alphabet, run))
                || spaced_base64(line)
        })
}

/// A path an anchor must never point at: `.git`, any `.env*` file, key and
/// credential files, or a path that itself looks like a secret.
pub(crate) fn secret_path(path: &str) -> bool {
    path.split(['/', '\\']).any(|segment| {
        let lower = segment.to_ascii_lowercase();
        crate::permission_lint::is_secret_segment(segment)
            || lower == ".git"
            || lower.starts_with(".env")
            || [".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx"]
                .iter()
                .any(|suffix| lower.ends_with(suffix))
    }) || secret_like(path)
}

/// `token: value`, `password = value`, `the password is value` and the like,
/// wherever they appear in prose. A placeholder such as `<token>` is not a
/// value. A plain word followed by more prose is not one either, as in
/// `password: at least 12 characters`.
fn key_value_secret(line: &str, defer: &mut impl FnMut(Candidate, Range<usize>) -> bool) -> bool {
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
            // `lower` has the same byte offsets as `line`. The key may run on
            // as an identifier, as in `SECRET_ACCESS_KEY` or `db_password`.
            let suffix = line[index + key.len()..]
                .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            let rest = suffix
                .trim_start_matches(['"', '\'', '`', '*'])
                .trim_start();
            let value = if let Some(value) = rest.strip_prefix([':', '=']) {
                value
            } else if rest
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("is "))
            {
                &rest[3..]
            } else {
                continue;
            };
            let value = value.trim_start().trim_start_matches(['"', '\'', '`']);
            let end = value
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ',' | ';'))
                .unwrap_or(value.len());
            let after = value[end..].trim_start_matches(['"', '\'', '`']);
            let value = value[..end].trim_end_matches(['.', ')', '!', '?']);
            if value.is_empty() || crate::indexer::placeholder_documentation_value(value) {
                continue;
            }
            let ends_clause = after.trim().is_empty()
                || after.starts_with([',', ';', '.', ')'])
                || after.trim_start().starts_with(['(', '-']);
            let word = value.chars().all(|c| c.is_ascii_alphabetic());
            let description = DESCRIPTIONS.contains(&value.to_ascii_lowercase().as_str());
            let plain = value.chars().count() >= 6
                && value.chars().any(|c| c.is_ascii_alphabetic())
                && !(word && description);
            if credential_shaped(value) || (ends_clause && plain) {
                let range = index..line.len() - suffix.len();
                let candidate = match key {
                    "token" => Candidate::TokenKey,
                    "api_key" if &line[range.clone()] == "api_key" => Candidate::ApiKey,
                    _ => return true,
                };
                if !defer(candidate, range) {
                    return true;
                }
            }
        }
    }
    false
}

/// A value that looks generated: letters with digits or symbols, mixed case,
/// or a long hex string.
fn credential_shaped(value: &str) -> bool {
    let len = value.chars().count();
    let letters = value.chars().any(|c| c.is_ascii_alphabetic());
    let digits = value.chars().any(|c| c.is_ascii_digit());
    let upper = value.chars().any(|c| c.is_ascii_uppercase());
    let lower = value.chars().any(|c| c.is_ascii_lowercase());
    let symbols = value.chars().any(|c| "!@#$%^&*+/_-~".contains(c));
    (len >= 6 && ((letters && (digits || symbols)) || (upper && lower)))
        || (len >= 16 && value.chars().all(|c| c.is_ascii_hexdigit()))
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

/// A registry token such as `npm_` followed by at least 16 more characters.
fn token_prefix(line: &str) -> bool {
    TOKEN_PREFIXES.iter().any(|prefix| {
        line.match_indices(prefix).any(|(index, _)| {
            let starts_token = line[..index]
                .chars()
                .next_back()
                .is_none_or(|previous| !previous.is_ascii_alphanumeric());
            let body = line[index + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .count();
            starts_token && body >= 16
        })
    })
}

/// PEM armour in any spelling: `BEGIN` or `END` between runs of at least
/// three dashes, with or without spaces.
fn pem_armour(line: &str) -> bool {
    let upper = line.to_ascii_uppercase();
    ["BEGIN", "END"].iter().any(|word| {
        upper.match_indices(word).any(|(index, _)| {
            let before = upper[..index].trim_end();
            before.ends_with("---")
                && upper[index..]
                    .find("---")
                    .is_some_and(|close| close > word.len())
        })
    })
}

/// A long run of base64 characters with upper and lower case and a digit or
/// `+`, or a run of letters only whose case looks random, as in a PEM body
/// line without digits. Hex digests and ordinary paths, with a `/`
/// every few characters, do not qualify.
fn base64_blob(line: &str, mut defer_alphabet: impl FnMut(Range<usize>) -> bool) -> bool {
    line.split(|c: char| !is_base64(c)).any(|run| {
        if run != ORDERED_ALPHABET {
            return base64_run(run);
        }
        let start = run.as_ptr().addr() - line.as_ptr().addr();
        !defer_alphabet(start..start + run.len())
    })
}

fn is_base64(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_')
}

fn base64_run(run: &str) -> bool {
    let len = run.len();
    if len < BASE64_RUN || run.bytes().filter(|b| *b == b'/').count() * 20 > len {
        return false;
    }
    let upper = run.bytes().any(|b| b.is_ascii_uppercase());
    let lower = run.bytes().any(|b| b.is_ascii_lowercase());
    let marked = run.bytes().any(|b| b.is_ascii_digit() || b == b'+');
    let flips = run
        .as_bytes()
        .windows(2)
        .filter(|pair| {
            pair[0].is_ascii_alphabetic()
                && pair[1].is_ascii_alphabetic()
                && pair[0].is_ascii_uppercase() != pair[1].is_ascii_uppercase()
        })
        .count();
    let letters = run.bytes().filter(u8::is_ascii_alphabetic).count();
    let capitals = run.bytes().filter(u8::is_ascii_uppercase).count();
    // Random letters are about half capitals and flip case at about every
    // other letter. A CamelCase identifier has far fewer of both.
    let random_case =
        capitals * 10 >= letters * 3 && capitals * 10 <= letters * 7 && flips * 3 >= letters;
    upper && lower && (marked || random_case)
}

/// Base64 broken into groups by spaces, such as `dGhp cyBp cyBh`. Every group
/// is at least 4 base64 characters, most of them look generated, and joined
/// they pass the blob test.
fn spaced_base64(line: &str) -> bool {
    let groups: Vec<&str> = line.split(' ').collect();
    let generated = |group: &str| {
        group
            .bytes()
            .any(|b| b.is_ascii_digit() || b == b'+' || b == b'/')
            || group.bytes().skip(1).any(|b| b.is_ascii_uppercase())
    };
    let mut start = 0;
    while start < groups.len() {
        let mut end = start;
        while end < groups.len() && groups[end].len() >= 4 && groups[end].chars().all(is_base64) {
            end += 1;
        }
        let window = &groups[start..end];
        if window.len() >= 3 {
            let joined: String = window.concat();
            let noisy = window.iter().filter(|group| generated(group)).count();
            if noisy * 4 >= window.len() * 3 && base64_run(&joined) {
                return true;
            }
        }
        start = end.max(start + 1);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{anchor_file_secret, secret_like, secret_path};

    #[test]
    fn anchors_check_getenv_aliases_across_lines_before_file_specific_rules() {
        for (path, prefix) in [("parser.py", "token = self._curr\n"), ("guide.md", "")] {
            let source = |key: &str| {
                format!("{prefix}from os import getenv as read\n\nx = read('{key}', 'a' + 'b')\n")
            };
            assert!(anchor_file_secret(path, &source("TOKEN")), "{path}");
            assert!(!anchor_file_secret(path, &source("MODE")), "{path}");
        }
    }

    #[test]
    fn anchors_may_not_point_at_secret_files() {
        for path in [
            ".env",
            "config/.env.production",
            ".envrc",
            ".git/config",
            "deploy/id_ed25519",
            "certs/server.pem",
            "certs/server.key",
            ".ssh/config",
            "home/.npmrc",
        ] {
            assert!(secret_path(path), "{path}");
        }
        for path in [
            "src/env.rs",
            "docs/environment.md",
            "src/gitignore.rs",
            "keys.rs",
        ] {
            assert!(!secret_path(path), "{path}");
        }
    }

    #[test]
    fn credentials_in_prose_urls_blobs_and_pem_are_secret() {
        for text in [
            "Use token: 9f8e7d6c5b4a for the mirror",
            "the deploy password = hunter2hunter2",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMIK7MDENGbPxRfiCY",
            "db_password: correcthorse",
            "The password is swordfish.",
            "the password is hunter2 on staging",
            "The token настройка. password: hunter2hunter2",
            "Our api key is 3f9a1c2b4d5e6f708192a3b4c5d6e7f8 for now",
            "Clone https://deploy:s3cretpass@git.example.com/repo.git",
            "Payload dGhpcyBpcyBhIHNlY3JldCBibG9iIHRoYXQgaXMgbG9uZw==1A",
            "Payload dGhp cyBp cyBh IHNl Y3Jl dCBi bG9i IHRo YXQg aXMg bG9u Zw==",
            "Publish with npm_a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8",
            "Publish with npm_abcdefghijklmnopqrstuvwxyz0123",
            "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
            "-----BEGIN OPENSSH PRIVATE KEY-----",
            "--- BEGIN RSA KEY ---",
            "QWxhZGRpbmpvcGVuc2VzYW1lQWxhZGRpbmpvcGVuc2VzYW1lUXdoYXRldmVyWW91",
            "kQbXrTzVmNwPyHsLdGfJcKaUeMiOtRnBvCxZqWlEjYhDgSuApFoIkLmNbQvXr",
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
            "password: at least 12 characters",
            "Never log the secret: always mask it",
            "The token is invalid after an hour.",
            "The API key is stored in the vault.",
            "Fail the run when the token is expired.",
            "The password is required.",
            "Use HashMap BTreeMap VecDeque HashSet BinaryHeap LinkedList here",
            "ThisIsAVeryLongCamelCaseIdentifierNameForTests stays readable",
            "Run npm_config_cache=/tmp npm ci only in CI",
            "Front matter starts with --- and ends with ---",
            "Raise max tokens: 4096 for long reviews",
            "The token настройка is optional.",
            "The password 中文 is optional.",
            "The secret 🔒 stays private.",
        ] {
            assert!(!secret_like(text), "{text}");
        }
    }
}
