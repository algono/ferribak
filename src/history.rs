//! One record per run in `.ferribak/history/`, for `ferribak history`.
//!
//! Records are numbered, so their order never depends on the clock, which can be wrong on
//! a Raspberry Pi. A record is rewritten atomically whenever a repository has something to
//! report, so a run that is killed keeps what it had already done.

use crate::{
    destination::{Destination, Key},
    engine::{RepoReport, Status},
    log,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufReader, Write},
    time::{SystemTime, UNIX_EPOCH},
};

/// Older records are deleted.
const KEEP_RUNS: usize = 365;

#[derive(Deserialize, Serialize)]
pub struct Run {
    pub run: u64,
    /// By this machine's clock.
    pub started_ms: u64,
    /// Whether every selected repository was processed.
    pub complete: bool,
    pub selected: usize,
    pub counts: Counts,
    /// The repositories that were not unchanged.
    pub repos: Vec<RepoReport>,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Counts {
    pub updated: usize,
    pub unchanged: usize,
    pub empty: usize,
    pub failed: usize,
}

impl Counts {
    pub fn of(reports: &[RepoReport]) -> Self {
        let mut counts = Self::default();
        for report in reports {
            *match report.status {
                Status::Updated => &mut counts.updated,
                Status::Unchanged => &mut counts.unchanged,
                Status::Empty => &mut counts.empty,
                Status::Failed => &mut counts.failed,
            } += 1;
        }
        counts
    }
}

/// Writes the record of the current run. The caller holds the destination's lock.
///
/// Failures are only warnings: the history must never fail a backup.
pub struct Recorder<'a> {
    destination: &'a dyn Destination,
    /// `None` if the existing records could not be listed, so that none is overwritten.
    number: Option<u64>,
    started_ms: u64,
    selected: usize,
    warned: bool,
}

impl<'a> Recorder<'a> {
    pub fn new(destination: &'a dyn Destination, selected: usize) -> Self {
        let mut recorder = Self {
            destination,
            number: None,
            started_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            selected,
            warned: false,
        };
        match records(destination) {
            Ok(records) => {
                recorder.number = Some(records.last().map_or(0, |(number, _)| *number) + 1);
            }
            Err(error) => recorder.warn(&error),
        }
        recorder
    }

    /// Saves progress if the newest report is worth keeping.
    pub fn progress(&mut self, reports: &[RepoReport]) {
        if reports
            .last()
            .is_some_and(|report| report.status != Status::Unchanged)
        {
            self.save(reports);
        }
    }

    /// Saves the final record and deletes the expired ones.
    pub fn finish(mut self, reports: &[RepoReport]) {
        self.save(reports);
        if let Err(error) = expire(self.destination, KEEP_RUNS) {
            self.warn(&error);
        }
    }

    fn save(&mut self, reports: &[RepoReport]) {
        let Some(number) = self.number else { return };
        let run = Run {
            run: number,
            started_ms: self.started_ms,
            complete: reports.len() == self.selected,
            selected: self.selected,
            counts: Counts::of(reports),
            repos: reports
                .iter()
                .filter(|report| report.status != Status::Unchanged)
                .cloned()
                .collect(),
        };
        if let Err(error) = write(self.destination, &run) {
            self.warn(&error);
        }
    }

    fn warn(&mut self, error: &anyhow::Error) {
        if !self.warned {
            log::warn(format_args!("the run history was not saved: {error:#}"));
            self.warned = true;
        }
    }
}

/// The stored records, newest first. Unreadable ones are returned as errors.
///
/// Each record is only opened when the iterator reaches it.
pub fn load(destination: &dyn Destination) -> Result<impl Iterator<Item = Result<Run>>> {
    Ok(records(destination)?
        .into_iter()
        .rev()
        .filter_map(move |(_, key)| match destination.open(&key) {
            // Expired by a running backup since it was listed.
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            opened => Some(opened.and_then(|reader| {
                serde_json::from_reader(BufReader::new(reader))
                    .with_context(|| format!("Invalid history record {key}"))
            })),
        }))
}

/// Every record with its number, oldest first. Other files are left alone.
fn records(destination: &dyn Destination) -> Result<Vec<(u64, Key)>> {
    let mut records = destination
        .list(&Key::new(&[".ferribak", "history"])?)?
        .into_iter()
        .filter_map(|object| {
            let name = object.key.as_str().rsplit('/').next()?;
            let number = name.strip_suffix(".json")?.parse().ok()?;
            Some((number, object.key))
        })
        .collect::<Vec<_>>();
    records.sort();
    Ok(records)
}

fn write(destination: &dyn Destination, run: &Run) -> Result<()> {
    let name = format!("{:010}.json", run.run);
    let key = Key::new(&[".ferribak", "history", &name])?;
    let text = log::redact(&serde_json::to_string(run)?);
    let mut staged = destination.stage(&key)?;
    staged.write_all(text.as_bytes())?;
    staged.finish()?;
    staged.promote()
}

fn expire(destination: &dyn Destination, keep: usize) -> Result<()> {
    let records = records(destination)?;
    for (_, key) in &records[..records.len().saturating_sub(keep)] {
        destination.delete(key)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::local::LocalDestination;
    use std::time::Duration;

    #[test]
    fn numbers_records_and_expires_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        LocalDestination::init(dir.path()).unwrap();
        let destination = LocalDestination::open(dir.path(), Duration::ZERO).unwrap();
        let _lock = destination.lock().unwrap();
        for _ in 0..3 {
            Recorder::new(&destination, 0).finish(&[]);
        }
        expire(&destination, 2).unwrap();
        Recorder::new(&destination, 0).finish(&[]);

        let numbers = load(&destination)
            .unwrap()
            .map(|run| run.unwrap().run)
            .collect::<Vec<_>>();
        assert_eq!(numbers, [4, 3, 2]);
    }

    #[test]
    fn skips_records_that_expire_after_being_listed() {
        let dir = tempfile::tempdir().unwrap();
        LocalDestination::init(dir.path()).unwrap();
        let destination = LocalDestination::open(dir.path(), Duration::ZERO).unwrap();
        let _lock = destination.lock().unwrap();
        for _ in 0..3 {
            Recorder::new(&destination, 0).finish(&[]);
        }

        let records = load(&destination).unwrap();
        expire(&destination, 1).unwrap();

        let numbers = records.map(|run| run.unwrap().run).collect::<Vec<_>>();
        assert_eq!(numbers, [3]);
    }
}
