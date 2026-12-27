use super::{GitAuth, Provider, Remote, RepoId, wildcard_match};
use crate::{
    config::{Discovery, GitHub as Config},
    log::{self, Secret},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::BTreeMap, thread, time::Duration};
use ureq::{Agent, http::HeaderMap};

const ATTEMPTS: u32 = 4;
const MAX_RATE_LIMIT_WAIT: u64 = 60;

pub struct GitHub<'a> {
    config: &'a Config,
    token: Option<Secret>,
    agent: Agent,
}

#[derive(Deserialize)]
struct ApiRepo {
    full_name: String,
    fork: bool,
    archived: bool,
}

impl<'a> GitHub<'a> {
    pub fn new(config: &'a Config, token: Option<Secret>) -> Self {
        let agent = Agent::config_builder()
            .user_agent(concat!("ferribak/", env!("CARGO_PKG_VERSION")))
            .http_status_as_error(false)
            // The endpoints used here do not redirect; never forward the token.
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Self {
            config,
            token,
            agent,
        }
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<(T, HeaderMap)> {
        let url = format!("{}{path}", self.config.api_url.as_str());
        let mut attempt = 1;
        loop {
            log::debug(format_args!("GET {url} (attempt {attempt})"));
            let mut request = self
                .agent
                .get(&url)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(token) = &self.token {
                request = request.header("Authorization", format!("Bearer {}", token.expose()));
            }
            let (error, wait) = match request.call() {
                Ok(mut response) => {
                    let status = response.status().as_u16();
                    match status {
                        200 => {
                            let headers = response.headers().clone();
                            let body = response
                                .body_mut()
                                .read_json()
                                .with_context(|| format!("Unexpected response from {url}"))?;
                            return Ok((body, headers));
                        }
                        401 => bail!("GitHub rejected the token (HTTP 401)"),
                        403 | 429 => match rate_limit_wait(response.headers()) {
                            Some(wait) if wait <= MAX_RATE_LIMIT_WAIT => {
                                (format!("rate limited (HTTP {status})"), wait)
                            }
                            Some(_) => bail!("GitHub API rate limit exceeded (HTTP {status})"),
                            None => bail!("GitHub denied access to {url} (HTTP {status})"),
                        },
                        500..=599 => (format!("HTTP {status}"), 1 << attempt),
                        _ => bail!("GitHub returned HTTP {status} for {url}"),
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

    fn list_accessible(&self) -> Result<Vec<ApiRepo>> {
        let discovery = &self.config.discovery;
        let affiliation = discovery
            .affiliation
            .iter()
            .map(|value| value.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut repos = Vec::new();
        for page in 1.. {
            let (batch, headers): (Vec<ApiRepo>, _) = self.get(&format!(
                "/user/repos?per_page=100&sort=full_name&affiliation={affiliation}&visibility={}&page={page}",
                discovery.visibility.as_str()
            ))?;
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

    fn discover(&self) -> Result<Vec<RepoId>> {
        let mut selected = BTreeMap::new();
        if self.config.discovery.enabled {
            if self.token.is_none() {
                bail!("Discovery needs a token: set FERRIBAK_GITHUB_TOKEN or github.token_file");
            }
            let found = self.list_accessible().context("Discovery failed")?;
            log::debug(format_args!(
                "the API returned {} repositories",
                found.len()
            ));
            for repo in found {
                if is_selected(&self.config.discovery, &repo) {
                    let id = RepoId::parse(&repo.full_name).map_err(anyhow::Error::msg)?;
                    selected.insert(id.key(), id);
                }
            }
        } else if self.token.is_some() {
            // Fails early on an expired token instead of once per repository.
            self.get::<serde::de::IgnoredAny>("/rate_limit")
                .context("Could not validate the token")?;
        }
        for id in &self.config.repos {
            selected.entry(id.key()).or_insert_with(|| id.clone());
        }
        if selected.is_empty() {
            bail!("No repositories selected; check the discovery filters and token permissions");
        }
        Ok(selected.into_values().collect())
    }

    fn remote(&self, repo: &RepoId) -> Remote {
        let web_url = &self.config.web_url;
        Remote {
            url: format!("{}/{repo}.git", web_url.as_str()),
            auth: self
                .token
                .clone()
                .filter(|_| !web_url.is_file())
                .map(|token| GitAuth {
                    origin: web_url.origin().to_owned(),
                    username: "x-access-token",
                    token,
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
    let number = |name: &str| headers.get(name)?.to_str().ok()?.parse::<u64>().ok();
    if let Some(wait) = number("retry-after") {
        return Some(wait);
    }
    (number("x-ratelimit-remaining") == Some(0)).then(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        number("x-ratelimit-reset").map_or(u64::MAX, |reset| reset.saturating_sub(now) + 1)
    })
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
}
