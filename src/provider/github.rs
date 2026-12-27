use super::{GitAuth, Provider, Remote, RepoId, wildcard_match};
use crate::{
    config::{Discovery, GitHub as Config, Token, token_sources},
    log::{self, BASIC_AUTH_USERNAME},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use ureq::{
    Agent, Body,
    http::{HeaderMap, Response},
};

const ATTEMPTS: u32 = 4;
const MAX_RATE_LIMIT_WAIT: u64 = 60;

/// Which token, by position, reads each repository; keyed by `RepoId::key`.
pub type Routes = BTreeMap<(String, String), usize>;

pub struct GitHub<'a> {
    config: &'a Config,
    tokens: Vec<Token>,
    /// Filled by `discover`; repositories not listed use the first token.
    routes: Routes,
    agent: Agent,
}

#[derive(Deserialize)]
struct ApiRepo {
    full_name: String,
    fork: bool,
    archived: bool,
}

impl<'a> GitHub<'a> {
    pub fn new(config: &'a Config, tokens: Vec<Token>) -> Self {
        let agent = Agent::config_builder()
            .user_agent(concat!("ferribak/", env!("CARGO_PKG_VERSION")))
            .http_status_as_error(false)
            // Never forward the token. Only a renamed repository redirects here.
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Self {
            config,
            tokens,
            routes: Routes::new(),
            agent,
        }
    }

    /// What `discover` learned, to hand to another instance with the same tokens.
    pub fn into_routes(self) -> Routes {
        self.routes
    }

    pub fn with_routes(mut self, routes: Routes) -> Self {
        self.routes = routes;
        self
    }

    fn token_for(&self, repo: &RepoId) -> Option<&Token> {
        let index = self.routes.get(&repo.key()).copied().unwrap_or(0);
        self.tokens.get(index)
    }

    fn get<T: DeserializeOwned>(&self, path: &str, token: &Token) -> Result<(T, HeaderMap)> {
        let url = format!("{}{path}", self.config.api_url.as_str());
        let mut response = self.send(&url, token)?;
        match response.status().as_u16() {
            200 => {
                let headers = response.headers().clone();
                let body = response
                    .body_mut()
                    .read_json()
                    .with_context(|| format!("Unexpected response from {url}"))?;
                Ok((body, headers))
            }
            status @ (403 | 429) => bail!("GitHub denied access to {url} (HTTP {status})"),
            status => bail!("GitHub returned HTTP {status} for {url}"),
        }
    }

    /// Sends a GET, retrying failures that may pass. Other answers, except a rejected
    /// token, are for the caller to judge.
    fn send(&self, url: &str, token: &Token) -> Result<Response<Body>> {
        let mut attempt = 1;
        loop {
            log::debug(format_args!("GET {url} (attempt {attempt})"));
            let request = self
                .agent
                .get(url)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("Authorization", format!("Bearer {}", token.secret.expose()));
            let (error, wait) = match request.call() {
                Ok(response) => {
                    let status = response.status().as_u16();
                    match status {
                        401 => bail!(
                            "GitHub rejected the token from {} (HTTP 401); tokens are read from {}",
                            token.source,
                            token_sources()
                        ),
                        403 | 429 => match rate_limit_wait(response.headers()) {
                            Some(wait) if wait <= MAX_RATE_LIMIT_WAIT => {
                                (format!("rate limited (HTTP {status})"), wait)
                            }
                            Some(_) => bail!(
                                "GitHub API rate limit exceeded (HTTP {status}) for the token from {}",
                                token.source
                            ),
                            None => return Ok(response),
                        },
                        500..=599 => (format!("HTTP {status}"), 1 << attempt),
                        _ => return Ok(response),
                    }
                }
                Err(error) => (error.to_string(), 1 << attempt),
            };
            if attempt == ATTEMPTS {
                bail!("Could not query {url}: {error}");
            }
            log::warn(format_args!("{url}: {error}; retrying in {wait}s"));
            thread::sleep(Duration::from_secs(wait));
            attempt += 1;
        }
    }

    fn can_see(&self, repo: &RepoId, token: &Token) -> Result<bool> {
        let url = format!("{}/repos/{repo}", self.config.api_url.as_str());
        match self.send(&url, token)?.status().as_u16() {
            // A redirect means the repository was renamed or moved; Git follows it.
            200 | 301 | 302 | 307 => Ok(true),
            403 | 404 | 451 => Ok(false),
            status => bail!("GitHub returned HTTP {status} for {url}"),
        }
    }

    /// Picks a token for a configured repository that no listing returned.
    fn route(&self, repo: &RepoId) -> Result<usize> {
        for (index, token) in self.tokens.iter().enumerate() {
            if self.can_see(repo, token)? {
                log::debug(format_args!(
                    "{repo}: using the token from {}",
                    token.source
                ));
                return Ok(index);
            }
        }
        // Left to fail on its own, without stopping the other repositories.
        log::warn(format_args!("no token can see {repo}"));
        Ok(0)
    }

    fn list_accessible(&self, token: &Token) -> Result<Vec<ApiRepo>> {
        let discovery = &self.config.discovery;
        let affiliation = discovery
            .affiliation
            .iter()
            .map(|value| value.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut repos = Vec::new();
        for page in 1.. {
            let path = format!(
                "/user/repos?per_page=100&sort=full_name&affiliation={affiliation}&visibility={}&page={page}",
                discovery.visibility.as_str()
            );
            let (batch, headers): (Vec<ApiRepo>, _) = self.get(&path, token)?;
            let empty = batch.is_empty();
            repos.extend(batch);
            // Link only signals that more pages exist; its URL is never followed.
            if empty || !has_next_page(&headers) {
                break;
            }
        }
        Ok(repos)
    }
}

impl Provider for GitHub<'_> {
    fn host_key(&self) -> String {
        if self.config.web_url.is_file() {
            return "local".into();
        }
        self.config
            .web_url
            .authority()
            .to_ascii_lowercase()
            .replace(
                |c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-',
                "_",
            )
    }

    fn discover(&mut self) -> Result<Vec<RepoId>> {
        let mut selected = BTreeMap::new();
        let mut routes = Routes::new();
        if self.config.discovery.enabled {
            if self.tokens.is_empty() {
                bail!("Discovery needs a token: set {}", token_sources());
            }
            for (index, token) in self.tokens.iter().enumerate() {
                let found = self
                    .list_accessible(token)
                    .with_context(|| format!("Discovery failed for {}", token.source))?;
                log::debug(format_args!(
                    "the API returned {} repositories for {}",
                    found.len(),
                    token.source
                ));
                if found.is_empty() && self.tokens.len() > 1 {
                    log::warn(format_args!(
                        "the token from {} lists no repositories; check its permissions and github.discovery.affiliation",
                        token.source
                    ));
                }
                for repo in found {
                    if is_selected(&self.config.discovery, &repo) {
                        let id = RepoId::parse(&repo.full_name).map_err(anyhow::Error::msg)?;
                        // The first token that lists a repository reads it.
                        routes.entry(id.key()).or_insert(index);
                        selected.entry(id.key()).or_insert(id);
                    }
                }
            }
        } else {
            // Fails early on an expired token instead of once per repository.
            for token in &self.tokens {
                self.get::<serde::de::IgnoredAny>("/rate_limit", token)
                    .with_context(|| {
                        format!("Could not validate the token from {}", token.source)
                    })?;
            }
        }
        for id in &self.config.repos {
            selected.entry(id.key()).or_insert_with(|| id.clone());
            // With one token there is nothing to choose; file:// remotes use none.
            if self.tokens.len() > 1
                && !self.config.web_url.is_file()
                && !routes.contains_key(&id.key())
            {
                routes.insert(id.key(), self.route(id)?);
            }
        }
        if selected.is_empty() {
            bail!("No repositories selected; check the discovery filters and token permissions");
        }
        self.routes = routes;
        Ok(selected.into_values().collect())
    }

    fn remote(&self, repo: &RepoId) -> Remote {
        let web_url = &self.config.web_url;
        Remote {
            url: format!("{}/{repo}.git", web_url.as_str()),
            auth: self
                .token_for(repo)
                .filter(|_| !web_url.is_file())
                .map(|token| GitAuth {
                    origin: web_url.origin().to_owned(),
                    username: BASIC_AUTH_USERNAME,
                    token: token.secret.clone(),
                }),
        }
    }
}

fn is_selected(discovery: &Discovery, repo: &ApiRepo) -> bool {
    let matches = |patterns: &[String]| {
        patterns
            .iter()
            .any(|pattern| wildcard_match(pattern, &repo.full_name))
    };
    (discovery.forks || !repo.fork)
        && (discovery.archived || !repo.archived)
        && matches(&discovery.include)
        && !matches(&discovery.exclude)
}

fn has_next_page(headers: &HeaderMap) -> bool {
    headers
        .get("link")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("rel=\"next\""))
}

/// Seconds to wait if the response is a rate limit, or `None` for a plain denial.
fn rate_limit_wait(headers: &HeaderMap) -> Option<u64> {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let number = |name: &str| text(name)?.parse::<u64>().ok();
    // Prefer the server's clock: a Raspberry Pi without a clock battery can be far off,
    // which would turn a short wait into an apparently huge one, or into none at all.
    let now = || {
        text("date").and_then(parse_http_date).unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        })
    };
    if let Some(wait) = number("retry-after") {
        return Some(wait);
    }
    if let Some(until) = text("retry-after").and_then(parse_http_date) {
        return Some(until.saturating_sub(now()));
    }
    (number("x-ratelimit-remaining") == Some(0)).then(|| {
        number("x-ratelimit-reset").map_or(u64::MAX, |reset| {
            reset.saturating_sub(now()).saturating_add(1)
        })
    })
}

/// Seconds since the epoch of a date such as `Sun, 06 Nov 1994 08:49:37 GMT`, the only
/// format HTTP allows servers to generate.
fn parse_http_date(value: &str) -> Option<u64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = value.split_once(", ")?.1.split(' ');
    let day = parts.next()?.parse::<u64>().ok()?;
    let name = parts.next()?;
    let month = MONTHS.iter().position(|month| *month == name)? as u64 + 1;
    let year = parts.next()?.parse::<u64>().ok()?;
    let mut time = parts
        .next()?
        .split(':')
        .map(|part| part.parse::<u64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    let valid = (1970..=9999).contains(&year)
        && (1..=31).contains(&day)
        && hour < 24
        && minute < 60
        && second <= 60
        && time.next().is_none()
        && parts.next() == Some("GMT")
        && parts.next().is_none();
    if !valid {
        return None;
    }
    // Days-from-civil, with years starting in March so leap days come last.
    let year = year - u64::from(month <= 2);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let year_of_era = year % 400;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = year / 400 * 146_097 + day_of_era - 719_468;
    Some(days * 86400 + hour * 3600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(full_name: &str, fork: bool, archived: bool) -> ApiRepo {
        ApiRepo {
            full_name: full_name.into(),
            fork,
            archived,
        }
    }

    #[test]
    fn filters_repositories() {
        let discovery = Discovery {
            include: vec!["me/*".into()],
            exclude: vec!["*/tmp-*".into()],
            ..Discovery::default()
        };
        assert!(is_selected(&discovery, &repo("me/a", false, true)));
        assert!(!is_selected(&discovery, &repo("me/a", true, false)));
        assert!(!is_selected(&discovery, &repo("me/tmp-a", false, false)));
        assert!(!is_selected(&discovery, &repo("org/a", false, false)));
        let no_archived = Discovery {
            archived: false,
            ..Discovery::default()
        };
        assert!(!is_selected(&no_archived, &repo("me/a", false, true)));
    }

    #[test]
    fn distinguishes_rate_limits_from_denials() {
        let mut headers = HeaderMap::new();
        assert_eq!(rate_limit_wait(&headers), None);
        headers.insert("x-ratelimit-remaining", "0".parse().unwrap());
        assert_eq!(rate_limit_wait(&headers), Some(u64::MAX));
        headers.insert("retry-after", "5".parse().unwrap());
        assert_eq!(rate_limit_wait(&headers), Some(5));
    }

    #[test]
    fn measures_rate_limit_waits_by_the_server_clock() {
        let mut headers = HeaderMap::new();
        let mut set = |name: &'static str, value: &str| {
            headers.insert(name, value.parse().unwrap());
            rate_limit_wait(&headers)
        };
        set("date", "Sun, 06 Nov 1994 08:49:37 GMT");
        set("x-ratelimit-remaining", "0");
        assert_eq!(set("x-ratelimit-reset", "784111807"), Some(31));
        assert_eq!(
            set("retry-after", "Sun, 06 Nov 1994 08:50:07 GMT"),
            Some(30)
        );
        assert_eq!(set("retry-after", "Sun, 06 Nov 1994 08:00:00 GMT"), Some(0));
        // Unreadable values fall back to the reset time.
        assert_eq!(set("retry-after", "soon"), Some(31));
    }

    #[test]
    fn parses_http_dates() {
        for (date, expected) in [
            ("Thu, 01 Jan 1970 00:00:00 GMT", 0),
            ("Tue, 29 Feb 2000 00:00:00 GMT", 951_782_400),
            ("Tue, 31 Dec 2024 23:59:59 GMT", 1_735_689_599),
        ] {
            assert_eq!(parse_http_date(date), Some(expected), "{date}");
        }
        for bad in [
            "",
            "5",
            "Sun, 06 Nov 1994 08:49:37 CET",
            "Sun, 06 Foo 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 25:00:00 GMT",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn missing_token_error_names_every_source() {
        let mut config = Config::default();
        config.discovery.enabled = true;
        let error = GitHub::new(&config, Vec::new())
            .discover()
            .unwrap_err()
            .to_string();
        let files = ["github.token_file", "github.token_files"];
        for source in crate::config::TOKEN_VARIABLES.iter().chain(&files) {
            assert!(error.contains(source), "{error}");
        }
    }
}
