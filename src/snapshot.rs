//! Bundle snapshots: creation, verification and rotation.
//!
//! Each snapshot is `<id>.bundle` plus a `<id>.json` manifest. The manifest is written
//! last, so only verified snapshots have one and only those count for rotation.
//!
//! An interrupted run can leave a bundle without a manifest. It is never deleted
//! automatically: `verify` reports it for the user to remove.

use crate::{
    destination::{Destination, Key, local::remove_dir},
    git::{self, RefState},
    shutdown,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_HEADER_LINE: u64 = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Manifest {
    pub repo: String,
    pub created_ms: u64,
    pub size: u64,
    pub sha256: String,
    /// Hash of `head` and `refs`, used to skip unchanged repositories.
    pub fingerprint: String,
    pub head: Option<String>,
    pub refs: BTreeMap<String, String>,
}

pub struct Snapshot {
    pub bundle: Key,
    pub size: u64,
}

/// The snapshots of one repository.
pub struct Series<'a> {
    destination: &'a dyn Destination,
    segments: Vec<String>,
}

impl<'a> Series<'a> {
    pub fn new(destination: &'a dyn Destination, segments: Vec<String>) -> Self {
        Self {
            destination,
            segments,
        }
    }

    fn key(&self, file: Option<&str>) -> Result<Key> {
        let mut segments = self.segments.iter().map(String::as_str).collect::<Vec<_>>();
        segments.extend(file);
        Key::new(&segments)
    }

    /// The newest snapshot, if its bundle is still present and has the right size.
    pub fn latest(&self) -> Result<Option<Manifest>> {
        let objects = self.destination.list(&self.key(None)?)?;
        let Some(manifest) = objects
            .iter()
            .rev()
            .find(|object| object.key.as_str().ends_with(".json"))
        else {
            return Ok(None);
        };
        let bundle = sibling(&manifest.key, "bundle")?;
        let manifest = read_manifest(self.destination, &manifest.key)?;
        let intact = objects
            .iter()
            .any(|object| object.key == bundle && object.size == manifest.size);
        Ok(intact.then_some(manifest))
    }

    /// The newest manifest, even if its bundle is gone: what was last backed up.
    pub fn last_manifest(&self) -> Result<Option<Manifest>> {
        self.manifests()?
            .last()
            .map(|key| read_manifest(self.destination, key))
            .transpose()
    }

    /// Bundles `repo`, verifies the stored copy and publishes it.
    pub fn create(
        &self,
        name: &str,
        repo: &Path,
        state: &RefState,
        scratch: &Path,
    ) -> Result<Snapshot> {
        let capabilities = self.destination.capabilities();
        ensure!(
            capabilities.atomic_promote,
            "The destination cannot publish snapshots atomically"
        );
        let created_ms = self.next_timestamp()?;
        let id = format_timestamp(created_ms);
        let bundle = self.key(Some(&format!("{id}.bundle")))?;

        let mut staged = self.destination.stage(&bundle)?;
        let (size, sha256) = git::create_bundle(repo, |source| {
            copy_hashed(source, &mut staged, capabilities.chunk_size)
        })?;
        staged.finish()?;
        let manifest = Manifest {
            repo: name.to_owned(),
            created_ms,
            size,
            sha256,
            fingerprint: state.fingerprint(),
            head: state.head.clone(),
            refs: state.refs.clone(),
        };
        verify(staged.reopen()?, &manifest, scratch).context("Verification failed")?;
        staged.promote()?;

        let mut staged = self.destination.stage(&sibling(&bundle, "json")?)?;
        staged.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
        staged.finish()?;
        staged.promote()?;
        Ok(Snapshot { bundle, size })
    }

    /// Deletes all but the newest `keep` snapshots. Bundles without a manifest are ignored.
    pub fn rotate(&self, keep: usize) -> Result<usize> {
        if keep == 0 {
            return Ok(0);
        }
        let manifests = self.manifests()?;
        let expired = &manifests[..manifests.len().saturating_sub(keep)];
        for manifest in expired {
            // The manifest goes last so that an interruption is finished next time.
            self.destination.delete(&sibling(manifest, "bundle")?)?;
            self.destination.delete(manifest)?;
        }
        Ok(expired.len())
    }

    fn manifests(&self) -> Result<Vec<Key>> {
        let objects = self.destination.list(&self.key(None)?)?;
        Ok(objects
            .into_iter()
            .map(|object| object.key)
            .filter(|key| key.as_str().ends_with(".json"))
            .collect())
    }

    /// The current time, but always after the newest snapshot: a Raspberry Pi without a
    /// clock battery can start in the past, and rotation relies on the order.
    fn next_timestamp(&self) -> Result<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Ok(match self.manifests()?.last() {
            Some(key) => now.max(read_manifest(self.destination, key)?.created_ms + 1),
            None => now,
        })
    }
}

/// The same key with another extension.
fn sibling(key: &Key, extension: &str) -> Result<Key> {
    let (stem, _) = key
        .as_str()
        .rsplit_once('.')
        .context("Snapshot without an extension")?;
    let name = format!("{stem}.{extension}");
    Key::new(&name.split('/').collect::<Vec<_>>())
}

fn read_manifest(destination: &dyn Destination, key: &Key) -> Result<Manifest> {
    serde_json::from_reader(BufReader::new(destination.open(key)?))
        .with_context(|| format!("Invalid manifest {key}"))
}

/// Checks every snapshot below `prefix`, reporting each result.
pub fn verify_all(
    destination: &dyn Destination,
    prefix: &Key,
    scratch: &Path,
    mut report: impl FnMut(&Key, Result<()>),
) -> Result<()> {
    let keys = destination
        .list(prefix)?
        .into_iter()
        .map(|object| object.key)
        .collect::<BTreeSet<_>>();
    for key in &keys {
        shutdown::check()?;
        if key.as_str().ends_with(".bundle") {
            let manifest = sibling(key, "json")?;
            let result = if keys.contains(&manifest) {
                read_manifest(destination, &manifest)
                    .and_then(|manifest| verify(destination.open(key)?, &manifest, scratch))
            } else {
                Err(anyhow!(
                    "No manifest: left by an interrupted run and safe to delete"
                ))
            };
            // An interrupted check says nothing about the bundle.
            shutdown::check()?;
            report(key, result);
        } else if key.as_str().ends_with(".json") {
            let bundle = sibling(key, "bundle")?;
            if !keys.contains(&bundle) {
                report(&bundle, Err(anyhow!("The bundle is missing")));
            }
        }
    }
    Ok(())
}

/// `git bundle verify` does not check the pack, so this checks the checksum, every object
/// in the pack and that the history is complete.
fn verify(stored: Box<dyn Read>, manifest: &Manifest, scratch: &Path) -> Result<()> {
    let mut reader = BufReader::new(HashingReader {
        inner: stored,
        hasher: Sha256::new(),
        size: 0,
    });
    let header = read_header(&mut reader)?;
    ensure!(
        header.refs == manifest.refs,
        "The bundle's refs do not match the repository"
    );
    let repo = scratch.join("verify.git");
    remove_dir(&repo)?;
    let result = git::check_pack(
        &repo,
        &header.object_format,
        &mut reader,
        manifest.refs.values(),
    );
    let removed = remove_dir(&repo);
    result?;
    removed?;
    let hashed = reader.into_inner();
    ensure!(
        hashed.size == manifest.size && git::hex(&hashed.hasher.finalize()) == manifest.sha256,
        "The stored bundle does not match its checksum"
    );
    Ok(())
}

struct HashingReader {
    inner: Box<dyn Read>,
    hasher: Sha256,
    size: u64,
}

impl Read for HashingReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        self.size += count as u64;
        Ok(count)
    }
}

fn copy_hashed(
    source: &mut dyn Read,
    target: &mut dyn Write,
    chunk_size: usize,
) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut size = 0;
    let mut chunk = Vec::with_capacity(chunk_size);
    loop {
        chunk.clear();
        Read::take(&mut *source, chunk_size as u64)
            .read_to_end(&mut chunk)
            .context("Could not read the bundle from Git")?;
        if chunk.is_empty() {
            return Ok((size, git::hex(&hasher.finalize())));
        }
        target
            .write_all(&chunk)
            .context("Could not write the bundle")?;
        hasher.update(&chunk);
        size += chunk.len() as u64;
    }
}

#[derive(Debug)]
struct Header {
    object_format: String,
    refs: BTreeMap<String, String>,
}

/// Reads a bundle header, leaving the reader at the start of the pack.
fn read_header(reader: &mut impl BufRead) -> Result<Header> {
    let mut next_line = || -> Result<String> {
        let mut line = Vec::new();
        reader
            .by_ref()
            .take(MAX_HEADER_LINE)
            .read_until(b'\n', &mut line)?;
        ensure!(line.pop() == Some(b'\n'), "The bundle header is truncated");
        String::from_utf8(line).context("The bundle header is not UTF-8")
    };
    ensure!(
        matches!(next_line()?.as_str(), "# v2 git bundle" | "# v3 git bundle"),
        "Not a Git bundle"
    );
    let mut header = Header {
        object_format: "sha1".into(),
        refs: BTreeMap::new(),
    };
    loop {
        let line = next_line()?;
        if line.is_empty() {
            return Ok(header);
        } else if let Some(capability) = line.strip_prefix('@') {
            match capability.split_once('=') {
                Some(("object-format", format @ ("sha1" | "sha256"))) => {
                    header.object_format = format.to_owned();
                }
                _ => bail!("Unsupported bundle capability {capability:?}"),
            }
        } else if line.starts_with('-') {
            bail!("The bundle depends on commits it does not contain");
        } else {
            let (oid, name) = line.split_once(' ').context("Invalid bundle header")?;
            if name != "HEAD" {
                header.refs.insert(name.to_owned(), oid.to_owned());
            }
        }
    }
}

/// Formats milliseconds since the epoch as a sortable `YYYYMMDDTHHMMSSmmmZ`.
pub fn format_timestamp(ms: u64) -> String {
    let (seconds, millis) = (ms / 1000, ms % 1000);
    let (days, time) = (seconds / 86400, seconds % 86400);
    // Civil-from-days, with years starting in March so leap days come last.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = era * 400 + year_of_era + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}{millis:03}Z",
        time / 3600,
        time / 60 % 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::local::LocalDestination;
    use std::time::Duration;

    #[test]
    fn formats_timestamps() {
        assert_eq!(format_timestamp(0), "19700101T000000000Z");
        assert_eq!(format_timestamp(951_782_400_000), "20000229T000000000Z");
        assert_eq!(format_timestamp(1_000_000_000_007), "20010909T014640007Z");
        assert_eq!(format_timestamp(1_735_689_599_999), "20241231T235959999Z");
    }

    #[test]
    fn parses_bundle_headers() {
        let mut data = &b"# v2 git bundle\nab refs/heads/main\nab HEAD\n\nPACK"[..];
        let header = read_header(&mut data).unwrap();
        assert_eq!(header.refs.len(), 1);
        assert_eq!(header.object_format, "sha1");
        assert_eq!(data, b"PACK");

        for bad in [
            "",
            "PACK\n\n",
            "# v2 git bundle\nab refs/heads/main\n",
            "# v2 git bundle\n-ab base\n\n",
            "# v3 git bundle\n@filter=blob:none\n\n",
        ] {
            assert!(read_header(&mut bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn rotation_keeps_the_newest_and_ignores_unverified_bundles() {
        let dir = tempfile::tempdir().unwrap();
        LocalDestination::init(dir.path()).unwrap();
        let destination = LocalDestination::open(dir.path(), Duration::ZERO).unwrap();
        let _lock = destination.lock().unwrap();
        let series = Series::new(&destination, vec!["bundles".into(), "r".into()]);
        for file in [
            "1.bundle", "1.json", "2.bundle", "2.json", "3.bundle", "3.json", "0.bundle",
        ] {
            let key = series.key(Some(file)).unwrap();
            destination.stage(&key).unwrap().promote().unwrap();
        }

        assert_eq!(series.rotate(0).unwrap(), 0);
        assert_eq!(series.rotate(5).unwrap(), 0);
        assert_eq!(series.rotate(2).unwrap(), 1);
        let left = destination
            .list(&series.key(None).unwrap())
            .unwrap()
            .iter()
            .map(|object| object.key.as_str().rsplit('/').next().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            left,
            ["0.bundle", "2.bundle", "2.json", "3.bundle", "3.json"]
        );
    }
}
