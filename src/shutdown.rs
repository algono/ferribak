//! Cooperative shutdown: a signal only raises a flag, which the rest of the program polls.
//!
//! Only Unix signals are handled. Elsewhere the flag is never raised and Ctrl-C keeps its
//! default behaviour.

use anyhow::{Result, bail};
use std::{
    fmt,
    sync::{
        atomic::{AtomicI32, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

/// How often blocking waits look at the flag.
pub const POLL: Duration = Duration::from_millis(100);

/// The signal that asked for the shutdown, or 0.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
const SIGNALS: [(libc::c_int, &str); 4] = [
    (libc::SIGINT, "SIGINT"),
    (libc::SIGTERM, "SIGTERM"),
    (libc::SIGHUP, "SIGHUP"),
    (libc::SIGQUIT, "SIGQUIT"),
];

/// The error of work that stopped, or did not start, because of a signal.
#[derive(Debug)]
pub struct Interrupted(i32);

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(unix)]
        for (signal, name) in SIGNALS {
            if signal == self.0 {
                return write!(f, "Interrupted by {name}");
            }
        }
        write!(f, "Interrupted by signal {}", self.0)
    }
}

impl std::error::Error for Interrupted {}

/// Turns SIGINT, SIGTERM, SIGHUP and SIGQUIT into a shutdown request. Signals that the parent set
/// to be ignored (as `nohup` does) stay ignored.
///
/// Git runs in its own session, so terminal signals (hang-up, Ctrl-\) only reach this
/// process, which has to stop Git itself.
pub fn install() {
    #[cfg(unix)]
    {
        extern "C" fn request(signal: libc::c_int) {
            // Nothing else here is allowed to allocate, lock or do I/O.
            SIGNAL.store(signal, Ordering::SeqCst);
        }
        for (signal, _) in SIGNALS {
            // SAFETY: both structures are valid for the calls, and the handler only
            // performs an atomic store, which is async-signal-safe.
            unsafe {
                let mut current: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, std::ptr::null(), &mut current);
                if current.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction =
                    request as extern "C" fn(libc::c_int) as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
    }
}

pub fn interrupted() -> Option<Interrupted> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(Interrupted(signal)),
    }
}

pub fn requested() -> bool {
    interrupted().is_some()
}

/// Fails with [`Interrupted`] once a shutdown has been requested.
pub fn check() -> Result<()> {
    interrupted().map_or(Ok(()), |interrupted| Err(interrupted.into()))
}

/// Runs blocking `work` that cannot poll the flag itself, and stops waiting for it on a
/// shutdown request. The abandoned thread ends with the process, so `work` must not
/// touch the destination.
pub fn unless_interrupted<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        // The receiver is gone if the wait was abandoned.
        let _ = sender.send(work());
    });
    loop {
        check()?;
        match receiver.recv_timeout(POLL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => bail!("A background task stopped unexpectedly"),
        }
    }
}
