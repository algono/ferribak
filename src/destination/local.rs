use super::{Capabilities, Destination, Key, Object, StagedObject};
use crate::{log, shutdown};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, File, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

const METADATA_DIR: &str = ".ferribak";
const LAYOUT_VERSION: &str = "1";
/// Pauses between attempts to rename something another program holds open (Windows).
const RENAME_RETRY_DELAYS_MS: [u64; 6] = [50, 100, 200, 400, 800, 1600];

#[derive(Debug)]
pub struct LocalDestination {
    root: PathBuf,
}

/// Held while the destination is in use; the OS releases it if the process dies.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

impl LocalDestination {
    /// Marks an existing directory as a destination.
    pub fn init(root: &Path) -> Result<()> {
        ensure!(
            root.is_dir(),
            "{} is not an existing directory; mount the disk and create it first",
            root.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if fs::metadata(root)?.dev() == fs::metadata("/")?.dev() {
                log::warn(format_args!(
                    "{} is on the system disk; if you expected an external disk, it is not mounted",
                    root.display()
                ));
            }
        }
        let metadata = root.join(METADATA_DIR);
        fs::create_dir_all(&metadata)
            .with_context(|| format!("Could not create {}", metadata.display()))?;
        let layout = metadata.join("layout");
        let mut file = File::create(&layout)
            .with_context(|| format!("Could not create {}", layout.display()))?;
        writeln!(file, "{LAYOUT_VERSION}")?;
        file.sync_all()?;
        sync_dir(&metadata)
    }

    /// Opens an initialized destination, waiting for the disk to spin up and mount.
    ///
    /// The marker prevents writing into an empty mount point when the disk is missing.
    pub fn open(root: &Path, wait: Duration) -> Result<Self> {
        let marker = root.join(METADATA_DIR).join("layout");
        let started = Instant::now();
        let mut announced = false;
        let layout = loop {
            shutdown::check()?;
            match fs::read_to_string(&marker) {
                Ok(layout) => break layout,
                Err(error) if started.elapsed() >= wait => {
                    return Err(error).with_context(|| {
                        format!(
                            "{} is not mounted or not initialized (run `ferribak init` once)",
                            root.display()
                        )
                    });
                }
                Err(error) => {
                    if !announced {
                        log::info(format_args!("Waiting for {}...", root.display()));
                        announced = true;
                    }
                    log::debug(format_args!("{}: {error}", marker.display()));
                    thread::sleep(Duration::from_secs(1));
                }
            }
        };
        ensure!(
            layout.trim() == LAYOUT_VERSION,
            "{} uses an unsupported layout version",
            root.display()
        );
        Ok(Self {
            root: root.to_owned(),
        })
    }

    /// Takes the exclusive lock and clears what an interrupted run left behind.
    pub fn lock(&self) -> Result<Lock> {
        let path = self.root.join(METADATA_DIR).join("lock");
        let file = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Could not open lock file {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                bail!("Another ferribak process is using {}", self.root.display())
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("Could not lock {}", path.display()));
            }
        }
        let scratch = self.scratch_dir();
        remove_dir(&scratch)?;
        fs::create_dir_all(&scratch)
            .with_context(|| format!("Could not create {}", scratch.display()))?;
        Ok(Lock { _file: file })
    }

    /// Temporary space on the destination's own file system, so that renames are atomic
    /// and a Raspberry Pi's SD card is not worn out.
    pub fn scratch_dir(&self) -> PathBuf {
        self.root.join(METADATA_DIR).join("tmp")
    }

    fn path(&self, key: &Key) -> PathBuf {
        let mut path = self.root.clone();
        path.extend(key.segments());
        path
    }
}

impl Destination for LocalDestination {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            atomic_promote: true,
            chunk_size: 1024 * 1024,
        }
    }

    fn local_root(&self) -> Option<&Path> {
        Some(&self.root)
    }

    fn stage(&self, key: &Key) -> Result<Box<dyn StagedObject>> {
        // Unique within this process, which holds the lock; short for Windows paths.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let staging = self.scratch_dir().join(format!("staged-{number}.partial"));
        let file = File::create(&staging)
            .with_context(|| format!("Could not create {}", staging.display()))?;
        Ok(Box::new(LocalStaged {
            file: Some(file),
            staging,
            target: self.path(key),
        }))
    }

    fn open(&self, key: &Key) -> Result<Box<dyn Read>> {
        open_file(&self.path(key))
    }

    fn list(&self, prefix: &Key) -> Result<Vec<Object>> {
        let mut objects = Vec::new();
        let segments = prefix.segments().collect::<Vec<_>>();
        list_into(&self.path(prefix), &segments, &mut objects)?;
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(objects)
    }

    fn delete(&self, key: &Key) -> Result<()> {
        let path = self.path(key);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("Could not delete {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

fn list_into(dir: &Path, segments: &[&str], objects: &mut Vec<Object>) -> Result<()> {
    let context = || format!("Could not list {}", dir.display());
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries.with_context(context)?,
    };
    for entry in entries {
        let entry = entry.with_context(context)?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let metadata = entry.metadata().with_context(context)?;
        let mut child = segments.to_vec();
        child.push(name);
        if metadata.is_dir() {
            list_into(&entry.path(), &child, objects)?;
        } else if metadata.is_file()
            && let Ok(key) = Key::new(&child)
        {
            objects.push(Object {
                key,
                size: metadata.len(),
            });
        }
    }
    Ok(())
}

struct LocalStaged {
    file: Option<File>,
    staging: PathBuf,
    target: PathBuf,
}

impl Write for LocalStaged {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match &mut self.file {
            Some(file) => file.write(data),
            None => Err(io::Error::other("the staged object is already finished")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StagedObject for LocalStaged {
    fn finish(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.sync_all()
                .with_context(|| format!("Could not flush {}", self.staging.display()))?;
        }
        Ok(())
    }

    fn reopen(&self) -> Result<Box<dyn Read>> {
        open_file(&self.staging)
    }

    fn promote(mut self: Box<Self>) -> Result<()> {
        self.finish()?;
        promote_path(&self.staging, &self.target)
    }
}

impl Drop for LocalStaged {
    fn drop(&mut self) {
        // Windows cannot delete open files.
        self.file = None;
        // Already gone after a successful promotion.
        if let Err(error) = fs::remove_file(&self.staging)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn(format_args!(
                "could not remove {}: {error}",
                self.staging.display()
            ));
        }
    }
}

fn open_file(path: &Path) -> Result<Box<dyn Read>> {
    let file = File::open(path).with_context(|| format!("Could not open {}", path.display()))?;
    Ok(Box::new(file))
}

/// Renames a finished file or directory into place, creating its parent directories.
pub fn promote_path(from: &Path, to: &Path) -> Result<()> {
    let parent = to.parent().context("The target has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| format!("Could not create {}", parent.display()))?;
    retry(|| fs::rename(from, to), is_transient, thread::sleep)
        .with_context(|| format!("Could not move {} into place", to.display()))?;
    sync_dir(parent)
}

/// Antivirus and indexing programs briefly open new files, which makes Windows refuse to
/// rename them: access denied (5), sharing violation (32) or lock violation (33).
/// Elsewhere open files can be renamed, so nothing is retried.
fn is_transient(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// Repeats `operation` while it fails transiently, at most once per retry delay.
fn retry(
    mut operation: impl FnMut() -> io::Result<()>,
    transient: impl Fn(&io::Error) -> bool,
    mut pause: impl FnMut(Duration),
) -> io::Result<()> {
    for delay in RENAME_RETRY_DELAYS_MS {
        match operation() {
            Err(error) if transient(&error) => {
                log::debug(format_args!("{error}; retrying in {delay}ms"));
                pause(Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    operation()
}

/// Makes renames durable. Windows offers no equivalent for directories.
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("Could not flush {}", path.display()))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn remove_dir(path: &Path) -> Result<()> {
    #[cfg(windows)]
    clear_readonly(path);
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("Could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Git marks pack files read-only, which blocks deletion on some Windows file systems.
/// Best effort: `remove_dir_all` reports whatever still cannot be deleted.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(path: &Path) {
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            clear_readonly(&entry.path());
        } else if metadata.permissions().readonly() {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            let _ = fs::set_permissions(entry.path(), permissions);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(dir: &tempfile::TempDir) -> (LocalDestination, Lock) {
        LocalDestination::init(dir.path()).unwrap();
        let destination = LocalDestination::open(dir.path(), Duration::ZERO).unwrap();
        let lock = destination.lock().unwrap();
        (destination, lock)
    }

    #[test]
    fn staged_objects_appear_only_after_promotion() {
        let dir = tempfile::tempdir().unwrap();
        let (destination, _lock) = destination(&dir);
        let prefix = Key::new(&["p"]).unwrap();
        let key = Key::new(&["p", "q", "x"]).unwrap();

        let mut staged = destination.stage(&key).unwrap();
        staged.write_all(b"data").unwrap();
        staged.finish().unwrap();
        assert!(staged.write_all(b"more").is_err());
        assert!(destination.list(&prefix).unwrap().is_empty());
        staged.promote().unwrap();

        let objects = destination.list(&prefix).unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!((&objects[0].key, objects[0].size), (&key, 4));
        destination.delete(&key).unwrap();
        destination.delete(&key).unwrap();
        assert!(destination.list(&prefix).unwrap().is_empty());
    }

    #[test]
    fn staged_objects_do_not_share_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let (destination, _lock) = destination(&dir);
        let keys = ["a", "b"].map(|name| Key::new(&[name]).unwrap());
        let mut staged = keys.each_ref().map(|key| destination.stage(key).unwrap());
        for (object, key) in staged.iter_mut().zip(&keys) {
            object.write_all(key.as_str().as_bytes()).unwrap();
        }
        for object in staged {
            object.promote().unwrap();
        }
        for key in &keys {
            let mut text = String::new();
            destination
                .open(key)
                .unwrap()
                .read_to_string(&mut text)
                .unwrap();
            assert_eq!(text, key.as_str());
        }
    }

    #[test]
    fn retries_only_transient_errors_a_bounded_number_of_times() {
        let attempts = |failures: usize, transient: bool| {
            let mut calls = 0;
            let result = retry(
                || {
                    calls += 1;
                    if calls <= failures {
                        Err(io::Error::other("busy"))
                    } else {
                        Ok(())
                    }
                },
                |_| transient,
                |_| {},
            );
            (calls, result.is_ok())
        };
        let limit = RENAME_RETRY_DELAYS_MS.len() + 1;
        assert_eq!(attempts(0, true), (1, true));
        assert_eq!(attempts(2, true), (3, true));
        assert_eq!(attempts(usize::MAX, true), (limit, false));
        assert_eq!(attempts(1, false), (1, false));
    }

    #[test]
    fn dropped_objects_leave_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let (destination, _lock) = destination(&dir);
        drop(destination.stage(&Key::new(&["x"]).unwrap()).unwrap());
        assert_eq!(fs::read_dir(destination.scratch_dir()).unwrap().count(), 0);
    }

    #[test]
    fn refuses_uninitialized_directories() {
        let dir = tempfile::tempdir().unwrap();
        let error = LocalDestination::open(dir.path(), Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("not mounted or not initialized"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn lock_is_exclusive_and_clears_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let (destination, lock) = destination(&dir);
        let leftover = destination.scratch_dir().join("old.partial");
        fs::write(&leftover, "x").unwrap();
        assert!(destination.lock().is_err());
        assert!(leftover.exists());
        drop(lock);
        let _lock = destination.lock().unwrap();
        assert!(!leftover.exists());
    }
}
