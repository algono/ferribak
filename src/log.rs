//! Diagnostics on stderr. Everything printed by the program goes through `redact`.

use std::{
    fmt,
    io::{self, Write},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

const MASK: &str = "[REDACTED]";
/// The HTTP Basic username that Git sends along with the token.
pub const BASIC_AUTH_USERNAME: &str = "x-access-token";
const TOKEN_PREFIXES: [&str; 6] = ["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"];

static DEBUG: AtomicBool = AtomicBool::new(false);
static SECRETS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A credential that cannot be printed by accident.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// Wraps the value and registers it, also as sent by HTTP Basic, for redaction.
    pub fn new(value: String) -> Self {
        let basic = base64(format!("{BASIC_AUTH_USERNAME}:{value}").as_bytes());
        let mut secrets = SECRETS.lock().unwrap_or_else(PoisonError::into_inner);
        secrets.extend([value.clone(), basic]);
        // Longest first: masking a secret contained in another would expose the rest.
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        drop(secrets);
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(MASK)
    }
}

pub fn enable_debug() {
    DEBUG.store(true, Ordering::Relaxed);
}

pub fn info(message: impl fmt::Display) {
    // Not eprintln!, which panics once a closed terminal makes stderr unwritable.
    let _ = writeln!(io::stderr(), "{}", redact(&message.to_string()));
}

pub fn warn(message: impl fmt::Display) {
    info(format_args!("Warning: {message}"));
}

pub fn debug(message: impl fmt::Display) {
    if DEBUG.load(Ordering::Relaxed) {
        info(format_args!("debug: {message}"));
    }
}

/// Standard Base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    bytes
        .chunks(3)
        .flat_map(|chunk| {
            let mut block = [0; 4];
            block[1..=chunk.len()].copy_from_slice(chunk);
            let bits = u32::from_be_bytes(block);
            (0..4).map(move |index| {
                if index <= chunk.len() {
                    char::from(ALPHABET[(bits >> (18 - 6 * index)) as usize & 63])
                } else {
                    '='
                }
            })
        })
        .collect()
}

/// Masks registered secrets, GitHub-shaped tokens and credentials in URLs.
pub fn redact(text: &str) -> String {
    let mut text = text.to_owned();
    for secret in SECRETS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
    {
        text = text.replace(secret.as_str(), MASK);
    }
    for prefix in TOKEN_PREFIXES {
        text = mask_after(&text, prefix, |rest| {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            (end > 0).then_some((0, end))
        });
    }
    mask_after(&text, "://", |rest| {
        let end = rest
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(rest.len());
        rest[..end].rfind('@').map(|at| (0, at))
    })
}

/// Replaces the range `find` reports in the text following each `marker`.
fn mask_after(text: &str, marker: &str, find: impl Fn(&str) -> Option<(usize, usize)>) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find(marker) {
        let (before, after) = rest.split_at(position + marker.len());
        output.push_str(before);
        rest = after;
        if let Some((start, end)) = find(rest) {
            output.push_str(&rest[..start]);
            output.push_str(MASK);
            rest = &rest[end..];
        }
    }
    output.push_str(rest);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_registered_secrets_and_known_shapes() {
        let secret = Secret::new("opaque-unit-test-credential".into());
        assert_eq!(format!("{secret:?}"), MASK);
        assert_eq!(
            redact("a opaque-unit-test-credential b"),
            format!("a {MASK} b")
        );
        assert!(!redact("x ghp_abc123DEF, y").contains("abc123DEF"));
        assert!(!redact("github_pat_11AA_bb").contains("11AA_bb"));
        assert_eq!(
            redact("fatal: 'https://user:pw@github.com/a/b' and https://x.y/@z"),
            format!("fatal: 'https://{MASK}@github.com/a/b' and https://x.y/@z")
        );
    }

    #[test]
    fn redacts_secrets_that_contain_one_another() {
        let _short = Secret::new("opaque-overlap".into());
        let _long = Secret::new("opaque-overlap-and-more".into());
        assert_eq!(redact("opaque-overlap-and-more"), MASK);
    }

    #[test]
    fn redacts_the_basic_authorization_value() {
        let _secret = Secret::new("opaque-unit-test-credential".into());
        assert_eq!(
            redact("Authorization: Basic eC1hY2Nlc3MtdG9rZW46b3BhcXVlLXVuaXQtdGVzdC1jcmVkZW50aWFs"),
            format!("Authorization: Basic {MASK}")
        );
    }

    #[test]
    fn encodes_base64() {
        for (text, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(text.as_bytes()), expected);
        }
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        let text = "Could not reach https://api.github.com/user/repos: é timeout";
        assert_eq!(redact(text), text);
    }
}
