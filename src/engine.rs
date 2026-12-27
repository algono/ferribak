use crate::{
    config::{Backup, Mode},
    destination::{
        Destination, Key,
        local::{promote_path, remove_dir},
    },
    git::{self, RefState},
    log,
    provider::{Provider, Remote, RepoId},
    snapshot::{self, Series},
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

const NOW_EMPTY: &str =
    "The remote no longer has any branches or tags; keeping the existing backup untouched";

pub struct Engine<'a> {
    pub provider: &'a dyn Provider,
    pub destination: &'a dyn Destination,
    pub backup: &'a Backup,
    /// Local working space, cleared at the start of every run.
    pub scratch: &'a Path,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Updated,
    Unchanged,
    Empty,
    Failed,
}

#[derive(Serialize)]
pub struct RepoReport {
    pub repo: String,
    pub status: Status,
    /// Newly stored snapshot, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_bytes: Option<u64>,
    pub rotated: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RepoReport {
    fn new(repo: &RepoId, status: Status) -> Self {
        Self {
            repo: repo.to_string(),
            status,
            snapshot: None,
            snapshot_bytes: None,
            rotated: 0,
            error: None,
        }
    }
}

#[derive(Serialize)]
pub struct CheckReport {
    pub item: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Engine<'_> {
    /// Backs up one repository at a time: parallel transfers only make a disk seek.
    pub fn run(&self, repos: &[RepoId]) -> Vec<RepoReport> {
        let total = repos.len();
        repos
            .iter()
            .enumerate()
            .map(|(index, repo)| {
                log::info(format_args!("[{}/{total}] {repo}", index + 1));
                self.back_up(repo).unwrap_or_else(|error| {
                    let error = log::redact(&format!("{error:#}"));
                    log::info(format_args!("Error: {repo}: {error}"));
                    RepoReport {
                        error: Some(error),
                        ..RepoReport::new(repo, Status::Failed)
                    }
                })
            })
            .collect()
    }

    fn back_up(&self, repo: &RepoId) -> Result<RepoReport> {
        let remote = self.provider.remote(repo);
        let advertised = git::remote_refs(&remote)?;
        let host = self.provider.host_key();
        let (owner, name) = repo.key();
        let series = Series::new(
            self.destination,
            vec!["bundles".into(), host.clone(), owner.clone(), name.clone()],
        );

        let (path, state, changed) = if self.backup.mode == Mode::Bundle {
            let latest = series.latest()?;
            if advertised.refs.is_empty() {
                ensure!(latest.is_none(), NOW_EMPTY);
                log::debug(format_args!("{repo}: the remote is empty; skipping"));
                return Ok(RepoReport::new(repo, Status::Empty));
            }
            if latest.is_some_and(|latest| latest.fingerprint == advertised.fingerprint()) {
                log::debug(format_args!(
                    "{repo}: unchanged since the latest snapshot; skipping"
                ));
                return Ok(RepoReport::new(repo, Status::Unchanged));
            }
            let path = self.scratch.join("clone.git");
            remove_dir(&path)?;
            git::clone_mirror(&remote, &path)?;
            let state = git::local_refs(&path)?;
            (path, state, true)
        } else {
            let path = self.mirror_path(&host, &owner, &name)?;
            let Some((state, changed)) = self.sync_mirror(&remote, &path, &advertised)? else {
                log::debug(format_args!("{repo}: the remote is empty; skipping"));
                return Ok(RepoReport::new(repo, Status::Empty));
            };
            (path, state, changed)
        };

        let status = if changed {
            Status::Updated
        } else {
            Status::Unchanged
        };
        let mut report = RepoReport::new(repo, status);
        if self.backup.mode == Mode::Mirror {
            return Ok(report);
        }
        let fingerprint = state.fingerprint();
        if series
            .latest()?
            .is_none_or(|latest| latest.fingerprint != fingerprint)
        {
            log::debug(format_args!(
                "{repo}: no snapshot of the current refs; creating one"
            ));
            let snapshot = series.create(&repo.to_string(), &path, &state, self.scratch)?;
            report.status = Status::Updated;
            report.snapshot_bytes = Some(snapshot.size);
            report.rotated = series
                .rotate(self.backup.keep_last)
                .with_context(|| format!("{} was stored, but rotation failed", snapshot.bundle))?;
            report.snapshot = Some(snapshot.bundle.to_string());
        } else {
            log::debug(format_args!(
                "{repo}: the latest snapshot is current; not creating one"
            ));
        }
        if self.backup.mode == Mode::Bundle {
            remove_dir(&path)?;
        }
        Ok(report)
    }

    fn mirror_path(&self, host: &str, owner: &str, name: &str) -> Result<PathBuf> {
        let key = Key::new(&["mirrors", host, owner, &format!("{name}.git")])?;
        let mut path = self
            .destination
            .local_root()
            .context("This destination cannot hold mirrors; use backup.mode = \"bundle\"")?
            .to_owned();
        path.extend(key.segments());
        Ok(path)
    }

    /// Returns the mirror's refs and whether they changed, or `None` if there is nothing
    /// to mirror.
    fn sync_mirror(
        &self,
        remote: &Remote,
        path: &Path,
        advertised: &RefState,
    ) -> Result<Option<(RefState, bool)>> {
        if !path.exists() {
            if advertised.refs.is_empty() {
                return Ok(None);
            }
            let staging = self.scratch.join("clone.git");
            remove_dir(&staging)?;
            git::clone_mirror(remote, &staging)?;
            let state = git::local_refs(&staging)?;
            promote_path(&staging, path)?;
            return Ok(Some((state, true)));
        }
        let before = git::local_refs(path)?;
        ensure!(!advertised.refs.is_empty(), NOW_EMPTY);
        if before == *advertised {
            log::debug(format_args!(
                "{}: the mirror is current; not fetching",
                path.display()
            ));
            return Ok(Some((before, false)));
        }
        git::update_mirror(remote, path, advertised.head.as_deref())?;
        let after = git::local_refs(path)?;
        let changed = after != before;
        Ok(Some((after, changed)))
    }
}

/// Checks everything stored in the destination, without network access.
pub fn verify(destination: &dyn Destination, scratch: &Path) -> Result<Vec<CheckReport>> {
    let mut reports = Vec::new();
    let mut report = |item: String, result: Result<()>| {
        let error = result.err().map(|error| log::redact(&format!("{error:#}")));
        match &error {
            Some(error) => log::info(format_args!("Error: {item}: {error}")),
            None => log::info(format_args!("OK {item}")),
        }
        reports.push(CheckReport {
            item,
            ok: error.is_none(),
            error,
        });
    };
    if let Some(root) = destination.local_root() {
        for path in find_mirrors(&root.join("mirrors"), 3)? {
            let item = path.strip_prefix(root).unwrap_or(&path);
            report(item.to_string_lossy().replace('\\', "/"), git::fsck(&path));
        }
    }
    snapshot::verify_all(
        destination,
        &Key::new(&["bundles"])?,
        scratch,
        |key, result| report(key.to_string(), result),
    )?;
    Ok(reports)
}

/// Directories exactly `depth` levels down: `host/owner/name.git`.
fn find_mirrors(dir: &Path, depth: usize) -> Result<Vec<PathBuf>> {
    if depth == 0 {
        return Ok(vec![dir.to_owned()]);
    }
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = fs::read_dir(dir)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("Could not list {}", dir.display()))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    let mut found = Vec::new();
    for entry in entries {
        if entry.path().is_dir() {
            found.extend(find_mirrors(&entry.path(), depth - 1)?);
        }
    }
    Ok(found)
}
