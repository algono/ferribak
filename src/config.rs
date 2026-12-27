use crate::{
    log::{self, Secret},
    provider::RepoId,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Checked in order. They are also removed from child processes.
pub const TOKEN_VARIABLES: [&str; 3] = ["FERRIBAK_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub github: GitHub,
    #[serde(default)]
    pub backup: Backup,
    pub destination: Destination,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitHub {
    /// Always backed up, regardless of the discovery filters.
    pub repos: Vec<RepoId>,
    pub token_file: Option<PathBuf>,
    /// Further tokens, e.g. one fine-grained token per organization.
    pub token_files: Vec<PathBuf>,
    pub api_url: BaseUrl,
    pub web_url: BaseUrl,
    pub discovery: Discovery,
}

impl Default for GitHub {
    fn default() -> Self {
        Self {
            repos: Vec::new(),
            token_file: None,
            token_files: Vec::new(),
            api_url: BaseUrl("https://api.github.com".into()),
            web_url: BaseUrl("https://github.com".into()),
            discovery: Discovery::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Discovery {
    pub enabled: bool,
    pub affiliation: Vec<Affiliation>,
    pub visibility: Visibility,
    pub forks: bool,
    pub archived: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl Default for Discovery {
    fn default() -> Self {
        Self {
            enabled: false,
            affiliation: vec![Affiliation::Owner],
            visibility: Visibility::All,
            forks: false,
            archived: true,
            include: vec!["*".into()],
            exclude: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Affiliation {
    Owner,
    Collaborator,
    OrganizationMember,
}

impl Affiliation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Collaborator => "collaborator",
            Self::OrganizationMember => "organization_member",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    All,
    Public,
    Private,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Backup {
    pub mode: Mode,
    /// Snapshots kept per repository; 0 disables rotation.
    pub keep_last: usize,
}

impl Default for Backup {
    fn default() -> Self {
        Self {
            mode: Mode::Both,
            keep_last: 7,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Mirror,
    Bundle,
    Both,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    pub path: PathBuf,
    /// How long to wait for an automounted disk to appear.
    #[serde(default = "default_wait_secs")]
    pub wait_secs: u64,
}

fn default_wait_secs() -> u64 {
    30
}

/// `scheme://authority[/path]` without credentials or a trailing slash.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
pub struct BaseUrl(String);

impl BaseUrl {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_file(&self) -> bool {
        self.0.starts_with("file://")
    }

    /// `scheme://authority`, used to scope credentials.
    pub fn origin(&self) -> &str {
        origin(&self.0)
    }

    pub fn authority(&self) -> &str {
        self.origin().split_once("://").map_or("", |(_, host)| host)
    }
}

pub fn origin(url: &str) -> &str {
    let start = url.find("://").map_or(0, |position| position + 3);
    let end = url[start..]
        .find('/')
        .map_or(url.len(), |position| start + position);
    &url[..end]
}

impl TryFrom<String> for BaseUrl {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        let url = Self(value.trim_end_matches('/').to_owned());
        // The messages omit the value because it may contain credentials.
        if url.0.contains(['@', '?', '#']) || url.0.contains(char::is_whitespace) {
            return Err("URLs must not contain credentials, queries or whitespace".into());
        }
        let authority = url.authority();
        // Only a numeric suffix is a port: `[::1]` has colons of its own.
        let host = match authority.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => host,
            _ => authority,
        };
        // Not for file://, where `C:` can be a Windows drive.
        if !url.is_file() && authority.ends_with(':') {
            return Err("URLs must not have an empty port".into());
        }
        let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        match url.0.split_once("://").map(|(scheme, _)| scheme) {
            Some("https") if !authority.is_empty() => Ok(url),
            Some("http") if loopback => Ok(url),
            Some("file") => Ok(url),
            _ => Err("URLs must use https:// (http:// only for loopback, or file://)".into()),
        }
    }
}

pub fn default_path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("Could not determine the configuration directory")?
        .join("ferribak")
        .join("config.toml"))
}

pub fn load(path: &Path) -> Result<Config> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("Could not read configuration {}", path.display()))?;
    parse(&text).with_context(|| format!("Invalid configuration {}", path.display()))
}

fn parse(text: &str) -> Result<Config> {
    let config: Config = toml::from_str(text).map_err(|error| {
        // The error's Display quotes the source line, which could hold a misplaced token.
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map_or(1, |before| before.matches('\n').count() + 1);
        anyhow::anyhow!("line {line}: {}", without_values(error.message()))
    })?;
    ensure!(
        config.destination.path.is_absolute(),
        "destination.path must be absolute"
    );
    ensure!(
        !config.github.api_url.is_file(),
        "github.api_url must be an HTTP(S) URL"
    );
    ensure!(
        config.github.discovery.enabled || !config.github.repos.is_empty(),
        "nothing to back up: set github.repos or github.discovery.enabled = true"
    );
    ensure!(
        !config.github.discovery.enabled || !config.github.discovery.affiliation.is_empty(),
        "github.discovery.affiliation must not be empty"
    );
    Ok(config)
}

/// A token and where it came from, for diagnostics.
#[derive(Clone, Debug)]
pub struct Token {
    pub source: String,
    pub secret: Secret,
}

/// Every place a token can come from.
pub fn token_sources() -> String {
    format!(
        "{}, github.token_file or github.token_files",
        TOKEN_VARIABLES.join(", ")
    )
}

/// The primary token (an environment variable, else `token_file`) followed by those in
/// `token_files`, without repeated values. Loading a token registers it for redaction.
pub fn load_tokens(github: &GitHub) -> Result<Vec<Token>> {
    let mut tokens: Vec<Token> = Vec::new();
    let primary = load_primary_token(github)?;
    let others = github.token_files.iter().map(|path| {
        let source = format!("token_files entry {}", path.display());
        read_token_file(path, source)
    });
    for token in primary.map(Ok).into_iter().chain(others) {
        let token = token?;
        if tokens
            .iter()
            .all(|known| known.secret.expose() != token.secret.expose())
        {
            log::debug(format_args!("using the token from {}", token.source));
            tokens.push(token);
        }
    }
    if tokens.is_empty() {
        log::debug("no token configured");
    }
    Ok(tokens)
}

/// Environment variables take precedence over `token_file`.
fn load_primary_token(github: &GitHub) -> Result<Option<Token>> {
    for name in TOKEN_VARIABLES {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            return Ok(Some(Token {
                source: name.to_owned(),
                secret: validate_token(&value, name)?,
            }));
        }
    }
    github
        .token_file
        .as_ref()
        .map(|path| {
            let source = format!("token_file {}", path.display());
            read_token_file(path, source)
        })
        .transpose()
}

fn read_token_file(path: &Path, source: String) -> Result<Token> {
    let value = fs::read_to_string(path)
        .with_context(|| format!("Could not read token file {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path)?.permissions().mode() & 0o077 != 0 {
            log::warn(format_args!(
                "token file {} is accessible by other users; run chmod 600",
                path.display()
            ));
        }
    }
    let secret = validate_token(&value, &source)?;
    Ok(Token { source, secret })
}

/// serde quotes a string of the wrong type, which could be a misplaced token.
fn without_values(message: &str) -> String {
    match (
        message.split_once("string \""),
        message.rsplit_once("\", expected"),
    ) {
        (Some((before, _)), Some((_, after))) => format!("{before}string, expected{after}"),
        _ => message.to_owned(),
    }
}

fn validate_token(value: &str, source: &str) -> Result<Secret> {
    let value = value.trim();
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_graphic()) {
        bail!("The token from {source} is empty or contains invalid characters");
    }
    Ok(Secret::new(value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_destination(text: &str) -> String {
        let path = if cfg!(windows) { "C:/b" } else { "/b" };
        format!("{text}\n[destination]\npath = \"{path}\"\n")
    }

    #[test]
    fn applies_defaults() {
        let config = parse(&with_destination("[github]\nrepos = [\"a/b\"]")).unwrap();
        assert_eq!(config.backup.mode, Mode::Both);
        assert_eq!(config.backup.keep_last, 7);
        assert_eq!(config.destination.wait_secs, 30);
        assert_eq!(config.github.web_url.origin(), "https://github.com");
        assert!(!config.github.discovery.enabled);
    }

    #[test]
    fn rejects_bad_configurations() {
        for text in [
            "",
            "[github]\nrepos = [\"../b\"]",
            "[github]\nrepos = [\"a/b\"]\nunknown = 1",
            "[github]\nrepos = [\"a/b\"]\nweb_url = \"http://example.com\"",
            "[github]\nrepos = [\"a/b\"]\nweb_url = \"https://u:p@example.com\"",
        ] {
            assert!(parse(&with_destination(text)).is_err(), "{text}");
        }
        assert!(parse("[github]\nrepos=[\"a/b\"]\n[destination]\npath = \"rel\"").is_err());
    }

    #[test]
    fn errors_do_not_quote_misplaced_tokens() {
        let error = parse(&with_destination("[github]\ntoken = \"opaque0123\"")).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("line 2"), "{message}");
        assert!(!message.contains("opaque0123"), "{message}");
    }

    #[test]
    fn allows_plain_http_only_for_loopback() {
        let parse = |url: &str| BaseUrl::try_from(url.to_owned());
        for url in [
            "http://localhost",
            "http://127.0.0.1:8080/api",
            "http://[::1]",
            "http://[::1]/api",
            "http://[::1]:8080",
        ] {
            assert!(parse(url).is_ok(), "{url}");
        }
        for url in [
            "http://[::2]",
            "http://[::1].example.com",
            "http://localhost:80.example.com",
            "http://localhost:",
            "http://127.0.0.1:/api",
            "http://[::1]:",
            "https://example.com:/",
        ] {
            assert!(parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn splits_origins() {
        assert_eq!(origin("https://h:1/a/b"), "https://h:1");
        assert_eq!(origin("https://h"), "https://h");
    }
}
