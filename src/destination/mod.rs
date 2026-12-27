pub mod local;

use anyhow::{Result, ensure};
use std::{
    fmt,
    io::{Read, Write},
    path::Path,
};

/// Where finished artifacts are stored.
///
/// Modelled as an object store with staged uploads so that SMB, SFTP or OneDrive can
/// implement it: write under a temporary name, read it back, then rename into place.
pub trait Destination {
    fn capabilities(&self) -> Capabilities;
    /// Directory where Git can operate directly, or `None` for remote storage, which
    /// therefore cannot hold live mirrors.
    fn local_root(&self) -> Option<&Path>;
    fn stage(&self, key: &Key) -> Result<Box<dyn StagedObject>>;
    fn open(&self, key: &Key) -> Result<Box<dyn Read>>;
    /// Every object below `prefix`; empty if there are none.
    fn list(&self, prefix: &Key) -> Result<Vec<Object>>;
    /// Succeeds if the object does not exist.
    fn delete(&self, key: &Key) -> Result<()>;
}

#[derive(Clone, Copy, Debug)]
pub struct Capabilities {
    /// `promote` makes the whole object visible at once.
    pub atomic_promote: bool,
    /// Preferred size of each write.
    pub chunk_size: usize,
}

/// An object that stays invisible until promoted. Dropping it discards the data.
/// Objects staged at the same time must not share temporary storage.
pub trait StagedObject: Write {
    /// Flushes everything to durable storage; no writes may follow.
    fn finish(&mut self) -> Result<()>;
    /// Reads the staged data back from the destination.
    fn reopen(&self) -> Result<Box<dyn Read>>;
    fn promote(self: Box<Self>) -> Result<()>;
}

#[derive(Clone, Debug)]
pub struct Object {
    pub key: Key,
    pub size: u64,
}

/// A `/`-separated relative name of plain ASCII segments, safe on the current platform.
///
/// Names that only Windows reserves (such as `aux`) are rejected only on Windows, so that
/// other systems can still back up such repositories.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key(String);

impl Key {
    pub fn new(segments: &[&str]) -> Result<Self> {
        ensure!(!segments.is_empty(), "Empty storage key");
        for segment in segments {
            ensure!(
                is_safe_segment(segment),
                "{segment:?} cannot be used as a file name on this platform"
            );
        }
        Ok(Self(segments.join("/")))
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_safe_segment(segment: &str) -> bool {
    segment.chars().any(|c| c != '.')
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !(cfg!(windows) && is_reserved_on_windows(segment))
}

fn is_reserved_on_windows(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix)
            .is_some_and(|rest| matches!(rest.as_bytes(), [b'1'..=b'9']))
    };
    segment.ends_with('.')
        || matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || numbered("com")
        || numbered("lpt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_reject_traversal_and_separators() {
        assert_eq!(Key::new(&["a", "b.c"]).unwrap().as_str(), "a/b.c");
        for bad in ["", ".", "..", "a/b", "a\\b", "c:", "a b"] {
            assert!(Key::new(&["x", bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn recognises_windows_device_names() {
        for name in ["aux", "NUL.git", "com1", "lpt9.x", "name."] {
            assert!(is_reserved_on_windows(name), "{name}");
        }
        for name in ["auxiliary", "com", "com10", "x.aux"] {
            assert!(!is_reserved_on_windows(name), "{name}");
        }
    }
}
