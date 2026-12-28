use crate::{
    changes::Changes,
    config::{Backup, Mode},
    destination::{
        Destination, Key,
        local::{promote_path, remove_dir},
    },
    git::{self, RefState},
    log,
    provider::{Provider, Remote, RepoId},
    shutdown,
    snapshot::{self, Series},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Updated,
    Unchanged,
    Empty,
    Failed,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::Unchanged => "unchanged",
            Self::Empty => "empty",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RepoReport {
    pub repo: String,
    pub status: Status,
    /// Newly stored snapshot, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_bytes: Option<u64>,
    pub rotated: usize,
    /// How the refs differ from the previous backup, if they do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<Changes>,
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
            changes: None,
            error: None,
        }
    }

    /// What happened, without the repository's name or the error.
    pub fn details(&self) -> Option<String> {
        match &self.changes {
            Some(changes) => Some(changes.describe()),
            None if self.status != Status::Updated => None,
            None if self.snapshot.is_some() => Some("new snapshot; no ref changes".into()),
            None => Some("mirror refreshed; no ref changes".into()),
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
    /// `progress` receives the reports so far after each repository.
    ///
    /// A shutdown request stops the run, so there are then fewer reports than `repos`.
    pub fn run(
        &self,
        repos: &[RepoId],
        mut progress: impl FnMut(&[RepoReport]),
    ) -> Vec<RepoReport> {
        let total = repos.len();
        let mut reports = Vec::with_capacity(total);
        for (index, repo) in repos.iter().enumerate() {
            if shutdown::requested() {
                break;
            }
            log::info(format_args!("[{}/{total}] {repo}", index + 1));
            let mut report = RepoReport::new(repo, Status::Unchanged);
            match self.back_up(repo, &mut report) {
                Ok(()) => {}
                // It was cut short, which says nothing about the repository.
                Err(_) if shutdown::requested() => break,
                Err(error) => {
                    let error = log::redact(&format!("{error:#}"));
                    log::info(format_args!("Error: {repo}: {error}"));
                    report.status = Status::Failed;
                    report.error = Some(error);
                }
            }
            let status = report.status.name();
            match report.details() {
                Some(details) => log::info(format_args!("  -> {status}: {details}")),
                None => log::info(format_args!("  -> {status}")),
            }
            reports.push(report);
            progress(&reports);
        }
        reports
    }

    /// Fills in `report` as facts become known, so that a later failure keeps them.
    fn back_up(&self, repo: &RepoId, report: &mut RepoReport) -> Result<()> {
        let remote = self.provider.remote(repo);
        let advertised = git::remote_refs(&remote)?;
        let host = self.provider.host_key();
        let (owner, name) = repo.key();
        let series = Series::new(
            self.destination,
            vec!["bundles".into(), host.clone(), owner.clone(), name.clone()],
        );

        // `before` is what the mirror held, if there was one.
        let (path, state, changed, before) = if self.backup.mode == Mode::Bundle {
            let latest = series.latest()?;
            if advertised.refs.is_empty() {
                ensure!(latest.is_none(), NOW_EMPTY);
                log::debug(format_args!("{repo}: the remote is empty; skipping"));
                report.status = Status::Empty;
                return Ok(());
            }
            if latest.is_some_and(|latest| latest.fingerprint == advertised.fingerprint()) {
                log::debug(format_args!(
                    "{repo}: unchanged since the latest snapshot; skipping"
                ));
                report.rotated = self.finish_rotation(&series)?;
                return Ok(());
            }
            let path = self.scratch.join("clone.git");
            remove_dir(&path)?;
            git::clone_mirror(&remote, &path)?;
            let state = git::local_refs(&path)?;
            // Emptied since it was listed.
            if state.refs.is_empty() {
                ensure!(series.latest()?.is_none(), NOW_EMPTY);
                remove_dir(&path)?;
                report.status = Status::Empty;
                return Ok(());
            }
            (path, state, true, None)
        } else {
            let path = self.mirror_path(&host, &owner, &name)?;
            let mut before = None;
            let synced = self.sync_mirror(&remote, &path, &advertised, &mut before);
            // A failed fetch can still have moved some refs, which no later run would see.
            if synced.is_err()
                && self.backup.mode == Mode::Mirror
                && let Some(before) = &before
                && let Ok(after) = git::local_refs(&path)
            {
                report.changes = Changes::between(Some(before), &after);
            }
            let Some((state, changed)) = synced? else {
                log::debug(format_args!("{repo}: the remote is empty; skipping"));
                report.status = Status::Empty;
                return Ok(());
            };
            (path, state, changed, before)
        };

        if changed {
            report.status = Status::Updated;
        }
        if self.backup.mode == Mode::Mirror {
            if changed {
                report.changes = Changes::between(before.as_ref(), &state);
            }
            return Ok(());
        }
        let fingerprint = state.fingerprint();
        if series
            .latest()?
            .is_none_or(|latest| latest.fingerprint != fingerprint)
        {
            log::debug(format_args!(
                "{repo}: no snapshot of the current refs; creating one"
            ));
            // The last snapshot, so that changes survive a run that failed to store one.
            let previous = series
                .last_manifest()?
                .map(|manifest| RefState {
                    head: manifest.head,
                    refs: manifest.refs,
                })
                .or(before);
            let snapshot = series.create(&repo.to_string(), &path, &state, self.scratch)?;
            report.status = Status::Updated;
            report.changes = Changes::between(previous.as_ref(), &state);
            report.snapshot_bytes = Some(snapshot.size);
            report.snapshot = Some(snapshot.bundle.to_string());
            report.rotated = series
                .rotate(self.backup.keep_last)
                .with_context(|| format!("{} was stored, but rotation failed", snapshot.bundle))?;
        } else {
            log::debug(format_args!(
                "{repo}: the latest snapshot is current; not creating one"
            ));
            // The mirror can lag behind the latest snapshot; say what it gained.
            if changed && let Some(before) = &before {
                report.changes = Changes::between(Some(before), &state);
            }
            report.rotated = self.finish_rotation(&series)?;
        }
        if self.backup.mode == Mode::Bundle {
            remove_dir(&path)?;
        }
        Ok(())
    }

    /// Retries a rotation that failed after an earlier run stored its snapshot.
    /// Only call this when the latest snapshot is intact and current.
    fn finish_rotation(&self, series: &Series) -> Result<usize> {
        series
            .rotate(self.backup.keep_last)
            .context("The latest snapshot is current, but rotation failed")
    }

    fn mirror_path(&self, host: &str, owner: &str, name: &str) -> Result<PathBuf> {
        // Bundles use the bare name as a directory, which Windows restricts more than
        // `name.git`. Checking it here makes every mode accept the same repositories.
        Key::new(&[name])?;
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
    /// to mirror. `previous` receives the refs of an existing mirror before any fetch.
    fn sync_mirror(
        &self,
        remote: &Remote,
        path: &Path,
        advertised: &RefState,
        previous: &mut Option<RefState>,
    ) -> Result<Option<(RefState, bool)>> {
        if !path.exists() {
            if advertised.refs.is_empty() {
                return Ok(None);
            }
            let staging = self.scratch.join("clone.git");
            remove_dir(&staging)?;
            git::clone_mirror(remote, &staging)?;
            let state = git::local_refs(&staging)?;
            // Emptied since it was listed.
            if state.refs.is_empty() {
                return Ok(None);
            }
            promote_path(&staging, path)?;
            return Ok(Some((state, true)));
        }
        let before = git::local_refs(path)?;
        *previous = Some(before.clone());
        ensure!(!advertised.refs.is_empty(), NOW_EMPTY);
        if before == *advertised {
            log::debug(format_args!(
                "{}: the mirror is current; not fetching",
                path.display()
            ));
            return Ok(Some((before, false)));
        }
        git::update_mirror(remote, path, advertised)?;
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
            let result = git::fsck(&path);
            // An interrupted check says nothing about the mirror.
            shutdown::check()?;
            report(item.to_string_lossy().replace('\\', "/"), result);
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

/// `*.git` directories exactly `depth` levels down: `host/owner/name.git`.
fn find_mirrors(dir: &Path, depth: usize) -> Result<Vec<PathBuf>> {
    if depth == 0 {
        // Anything else was not created by us.
        let mirror = dir.extension().is_some_and(|extension| extension == "git");
        return Ok(mirror.then(|| dir.to_owned()).into_iter().collect());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::GitHub as GitHubConfig, destination::local::LocalDestination,
        provider::github::GitHub,
    };
    use std::{process::Command, time::Duration};

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// `advertised` is deliberately stale: the remote is emptied after it was listed.
    #[test]
    fn a_remote_emptied_after_listing_does_not_touch_the_mirror() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("remote.git");
        git(&source, &["init", "--quiet", "--bare"]);
        let file = dir.path().join("file");
        fs::write(&file, "content").unwrap();
        let oid = git(&source, &["hash-object", "-w", file.to_str().unwrap()]);
        git(&source, &["update-ref", "refs/tags/one", &oid]);
        let remote = Remote {
            url: source.to_str().unwrap().to_owned(),
            auth: None,
        };
        let advertised = git::remote_refs(&remote).unwrap();

        LocalDestination::init(dir.path()).unwrap();
        let destination = LocalDestination::open(dir.path(), Duration::ZERO).unwrap();
        let _lock = destination.lock().unwrap();
        let config = GitHubConfig::default();
        let provider = GitHub::new(&config, Vec::new());
        let engine = Engine {
            provider: &provider,
            destination: &destination,
            backup: &Backup::default(),
            scratch: &destination.scratch_dir(),
        };
        let mirror = dir.path().join("mirror.git");
        engine
            .sync_mirror(&remote, &mirror, &advertised, &mut None)
            .unwrap()
            .unwrap();

        // Another ref appears so that the mirror is stale, then everything goes.
        git(&source, &["update-ref", "refs/tags/two", &oid]);
        let stale = git::remote_refs(&remote).unwrap();
        git(&source, &["update-ref", "-d", "refs/tags/one"]);
        git(&source, &["update-ref", "-d", "refs/tags/two"]);
        assert!(
            engine
                .sync_mirror(&remote, &mirror, &stale, &mut None)
                .is_err()
        );
        assert_eq!(git::local_refs(&mirror).unwrap(), advertised);

        let new = dir.path().join("new.git");
        let synced = engine
            .sync_mirror(&remote, &new, &advertised, &mut None)
            .unwrap();
        assert!(synced.is_none());
        assert!(!new.exists());
    }
}
