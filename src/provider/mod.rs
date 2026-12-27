pub mod github;

use crate::log::Secret;
use anyhow::Result;
use serde::Deserialize;
use std::fmt;

/// A Git host. Adding one means listing its repositories and describing how to reach them.
pub trait Provider {
    /// Portable directory name that separates this host's backups from others.
    fn host_key(&self) -> String;
    /// Selected repositories, without duplicates. Errors are fatal for the whole run.
    fn discover(&mut self) -> Result<Vec<RepoId>>;
    fn remote(&self, repo: &RepoId) -> Remote;
}

pub struct Remote {
    /// Never contains credentials.
    pub url: String,
    pub auth: Option<GitAuth>,
}

#[derive(Clone)]
pub struct GitAuth {
    /// The only `scheme://host[:port]` that may receive the token.
    pub origin: String,
    pub username: &'static str,
    pub token: Secret,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct RepoId {
    owner: String,
    name: String,
}

impl RepoId {
    pub fn parse(value: &str) -> Result<Self, String> {
        let valid = |part: &str| {
            !part.is_empty()
                && !part.starts_with('-')
                && part.chars().any(|c| c != '.')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        match value.split_once('/') {
            Some((owner, name)) if valid(owner) && valid(name) => Ok(Self {
                owner: owner.into(),
                name: name.into(),
            }),
            _ => Err("repositories must be written as OWNER/NAME".into()),
        }
    }

    /// GitHub names are case-insensitive, so storage uses lowercase.
    pub fn key(&self) -> (String, String) {
        (
            self.owner.to_ascii_lowercase(),
            self.name.to_ascii_lowercase(),
        )
    }
}

impl TryFrom<String> for RepoId {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        Self::parse(&value)
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Case-insensitive match where `*` stands for any text, including `/`.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.to_ascii_lowercase(), text.to_ascii_lowercase());
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return rest.is_empty();
    }
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(position) => rest = &rest[position + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_safe_repository_names() {
        assert_eq!(RepoId::parse("A/b.C_1").unwrap().to_string(), "A/b.C_1");
        assert_eq!(
            RepoId::parse("A/B").unwrap().key(),
            ("a".into(), "b".into())
        );
        for bad in [
            "", "a", "a/", "/b", "a/..", "a/b/c", "a/b c", "-a/b", "a\\b/c",
        ] {
            assert!(RepoId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn matches_wildcards() {
        for (pattern, text, expected) in [
            ("*", "a/b", true),
            ("me/*", "Me/repo", true),
            ("me/*", "you/repo", false),
            ("*/x-*-z", "me/x-y-z", true),
            ("*/x-*-z", "me/x-y", false),
            ("me/repo", "me/repo", true),
            ("me/repo", "me/repo2", false),
            ("ab*ba", "aba", false),
        ] {
            assert_eq!(wildcard_match(pattern, text), expected, "{pattern} {text}");
        }
    }
}
