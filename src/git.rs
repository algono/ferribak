//! Runs the system `git`, without a shell.

use crate::{
    config::{TOKEN_VARIABLES, origin},
    log::{self, Secret},
    provider::Remote,
    shutdown,
};
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    io::{Read, Write},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread::{self, JoinHandle},
};
#[cfg(unix)]
use std::{
    sync::mpsc::{self, RecvTimeoutError},
    time::Duration,
};

/// How long an interrupted Git has to remove its lock and temporary files before it is
/// killed.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(5);

const ASKPASS_ORIGIN: &str = "FERRIBAK_ASKPASS_ORIGIN";
const ASKPASS_USERNAME: &str = "FERRIBAK_ASKPASS_USERNAME";
const ASKPASS_TOKEN: &str = "FERRIBAK_ASKPASS_TOKEN";

/// Would redirect our commands (e.g. when run from a Git hook) or unmask credentials.
const UNSAFE_VARIABLES: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_TRACE_REDACT",
];

/// Flaws found in the history of healthy old repositories. They are not disk damage.
const TOLERATED_FLAWS: [&str; 10] = [
    "badDate",
    "badDateOverflow",
    "badEmail",
    "badName",
    "badTimezone",
    "duplicateEntries",
    "missingEmail",
    "missingNameBeforeEmail",
    "missingSpaceBeforeDate",
    "missingSpaceBeforeEmail",
];

/// The refs and default branch of a repository at one point in time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RefState {
    /// Target of a symbolic HEAD, if that ref exists.
    pub head: Option<String>,
    pub refs: BTreeMap<String, String>,
}

impl RefState {
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(format!("HEAD {}\n", self.head.as_deref().unwrap_or("-")));
        for (name, oid) in &self.refs {
            hasher.update(format!("{oid} {name}\n"));
        }
        hex(&hasher.finalize())
    }

    fn parse(output: &str) -> Self {
        let mut state = Self::default();
        for line in output.lines() {
            let Some((value, name)) = line.split_once('\t') else {
                continue;
            };
            if let Some(target) = value.strip_prefix("ref: ") {
                if name == "HEAD" {
                    state.head = Some(target.to_owned());
                }
            } else if name.starts_with("refs/") && !name.ends_with("^{}") {
                state.refs.insert(name.to_owned(), value.to_owned());
            }
        }
        state.normalized()
    }

    fn normalized(mut self) -> Self {
        self.head = self.head.filter(|head| self.refs.contains_key(head));
        self
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn check_available() -> Result<()> {
    let version = output(command(None).arg("--version")).context("Git is required")?;
    log::debug(version.trim());
    Ok(())
}

pub fn remote_refs(remote: &Remote) -> Result<RefState> {
    let mut command = network_command(None, remote)?;
    command.args(["ls-remote", "--symref", "--", &remote.url]);
    Ok(RefState::parse(&output(&mut command)?))
}

pub fn local_refs(repo: &Path) -> Result<RefState> {
    let refs =
        output(command(Some(repo)).args(["for-each-ref", "--format=%(objectname)%09%(refname)"]))?;
    let mut state = RefState::parse(&refs);
    // Fails on a detached HEAD, which has no target to record.
    state.head = output(command(Some(repo)).args(["symbolic-ref", "--quiet", "HEAD"]))
        .ok()
        .map(|head| head.trim().to_owned());
    // An interrupted command must not pass for a detached HEAD.
    shutdown::check()?;
    Ok(state.normalized())
}

pub fn clone_mirror(remote: &Remote, target: &Path) -> Result<()> {
    let mut command = network_command(None, remote)?;
    command
        .args(["clone", "--quiet", "--mirror", "--", &remote.url])
        .arg(target);
    output(&mut command).map(drop)
}

/// Makes the mirror match the remote, including deleted and force-pushed refs.
///
/// Fails without pruning anything if the remote lost the advertised default branch (or,
/// lacking one, the first advertised ref), so a remote emptied since it was listed cannot
/// wipe the mirror.
pub fn update_mirror(remote: &Remote, repo: &Path, advertised: &RefState) -> Result<()> {
    let head = advertised.head.as_deref();
    // Git requires a ref named without a wildcard to exist, and checks that against the
    // same ref advertisement it prunes by, before pruning.
    let required = head
        .or_else(|| advertised.refs.keys().next().map(String::as_str))
        .context("The remote advertised no refs")?;
    let mut fetch = network_command(Some(repo), remote)?;
    // Not --atomic: that fails when a branch `a` is replaced by `a/b`.
    fetch.args([
        "fetch",
        "--quiet",
        "--prune",
        "--no-write-fetch-head",
        "--",
        &remote.url,
        "+refs/*:refs/*",
        required,
    ]);
    output(&mut fetch)?;
    if let Some(head) = head {
        output(command(Some(repo)).args(["symbolic-ref", "HEAD", head]))?;
    }
    Ok(())
}

pub fn fsck(repo: &Path) -> Result<()> {
    let mut command = command(Some(repo));
    for flaw in TOLERATED_FLAWS {
        command.arg("-c").arg(format!("fsck.{flaw}=warn"));
    }
    command.args(["fsck", "--full", "--no-dangling", "--no-progress"]);
    output(&mut command).map(drop)
}

/// Streams a bundle of every ref to `consume`.
pub fn create_bundle<T>(
    repo: &Path,
    consume: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    let mut command = command(Some(repo));
    command
        .args(["bundle", "create", "--quiet", "-", "--all"])
        .stdout(Stdio::piped());
    let mut process = Process::spawn(&mut command)?;
    let mut stdout = process.child.stdout.take().context("Missing stdout")?;
    let result = consume(&mut stdout);
    // Closing the pipe stops Git if the consumer gave up early.
    drop(stdout);
    match result {
        Ok(value) => process.wait().map(|()| value),
        Err(error) => {
            // The consumer's error is the cause; Git only saw a closed pipe.
            if let Err(git) = process.wait() {
                log::debug(format_args!("{git:#}"));
            }
            Err(error)
        }
    }
}

/// Indexes a complete pack into a new repository at `scratch`, checking every object,
/// and confirms that everything reachable from `tips` is present.
pub fn check_pack<'a>(
    scratch: &Path,
    object_format: &str,
    pack: &mut dyn Read,
    tips: impl Iterator<Item = &'a String>,
) -> Result<()> {
    let format = format!("--object-format={object_format}");
    output(
        command(None)
            .args(["init", "--quiet", "--bare", &format, "--"])
            .arg(scratch),
    )?;
    feed(scratch, &["index-pack", "--stdin"], pack).context("The bundle's pack is damaged")?;
    let tips = tips.map(|tip| format!("{tip}\n")).collect::<String>();
    feed(
        scratch,
        &["rev-list", "--objects", "--quiet", "--stdin"],
        &mut tips.as_bytes(),
    )
    .context("The bundle is incomplete")
}

fn feed(repo: &Path, args: &[&str], input: &mut dyn Read) -> Result<()> {
    let mut command = command(Some(repo));
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    let mut process = Process::spawn(&mut command)?;
    let mut stdin = process.child.stdin.take().context("Missing stdin")?;
    let copied = std::io::copy(input, &mut stdin).and_then(|_| stdin.flush());
    drop(stdin);
    // Git's own error explains a broken pipe better than the write failure.
    process.wait()?;
    copied.context("Could not send data to Git")
}

fn command(repo: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    for name in UNSAFE_VARIABLES.iter().chain(&TOKEN_VARIABLES) {
        command.env_remove(name);
    }
    command
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        // Background maintenance would outlive the lock and keep the disk awake.
        .args(["-c", "gc.autoDetach=false"])
        .args(["-c", "maintenance.autoDetach=false"])
        // External disks lose power more often than internal ones.
        .args(["-c", "core.fsync=all"]);
    if cfg!(windows) {
        command.args(["-c", "core.longPaths=true"]);
    }
    if let Some(repo) = repo {
        command.arg("--git-dir").arg(repo);
    }
    command
}

fn network_command(repo: Option<&Path>, remote: &Remote) -> Result<Command> {
    let mut command = command(repo);
    command
        // Give up on stalled transfers instead of holding the lock forever.
        .args(["-c", "http.lowSpeedLimit=1000"])
        .args(["-c", "http.lowSpeedTime=60"])
        // Clears configured helpers, which would otherwise store our token.
        .args(["-c", "credential.helper="]);
    match &remote.auth {
        Some(auth) => {
            // A user's `url.*.insteadOf` (often HTTPS to SSH) would bypass the token.
            // The longest match wins, so this keeps the URL as it is.
            command
                .arg("-c")
                .arg(format!("url.{0}.insteadOf={0}", remote.url))
                .env("GIT_ASKPASS", env::current_exe()?)
                .env(ASKPASS_ORIGIN, &auth.origin)
                .env(ASKPASS_USERNAME, auth.username)
                .env(ASKPASS_TOKEN, auth.token.expose());
        }
        None => {
            // An empty value disables prompting programs, including core.askPass.
            command.env("GIT_ASKPASS", "").env("SSH_ASKPASS", "");
        }
    }
    Ok(command)
}

/// Answers Git's credential prompt when this program was started as `GIT_ASKPASS`.
/// Returns `None` in a normal invocation.
pub fn askpass() -> Option<Result<String>> {
    let allowed = env::var(ASKPASS_ORIGIN).ok()?;
    let username = env::var(ASKPASS_USERNAME).ok()?;
    let token = Secret::new(env::var(ASKPASS_TOKEN).ok()?);
    let prompt = env::args().nth(1).unwrap_or_default();
    Some(answer_prompt(&prompt, &allowed, &username, &token))
}

fn answer_prompt(prompt: &str, allowed: &str, username: &str, token: &Secret) -> Result<String> {
    let url = prompt
        .split('\'')
        .nth(1)
        .context("Unrecognized credential prompt")?;
    let requested = origin(url);
    let requested = match (requested.split_once("://"), requested.rsplit_once('@')) {
        (Some((scheme, _)), Some((_, host))) => format!("{scheme}://{host}"),
        _ => requested.to_owned(),
    };
    ensure!(
        requested.eq_ignore_ascii_case(allowed),
        "Refusing to send the token to {requested}"
    );
    if prompt.starts_with("Username") {
        Ok(username.to_owned())
    } else if prompt.starts_with("Password") {
        Ok(token.expose().to_owned())
    } else {
        bail!("Unrecognized credential prompt")
    }
}

fn output(command: &mut Command) -> Result<String> {
    command.stdout(Stdio::piped());
    let mut process = Process::spawn(command)?;
    let mut pipe = process.child.stdout.take().context("Missing stdout")?;
    let mut stdout = Vec::new();
    let read = pipe.read_to_end(&mut stdout);
    drop(pipe);
    process.wait()?;
    read.context("Could not read from git")?;
    String::from_utf8(stdout).context("Git returned text that is not UTF-8")
}

/// A running command whose stderr is drained in the background to avoid deadlocks.
///
/// On Unix it leads its own session, and a shutdown request stops that whole process
/// group, including helpers such as `git-remote-https`. That unblocks whoever is reading
/// from or writing to it.
struct Process {
    subcommand: String,
    child: Child,
    stderr: JoinHandle<String>,
    #[cfg(unix)]
    watcher: Watcher,
}

impl Process {
    /// Fails without starting anything once a shutdown has been requested.
    fn spawn(command: &mut Command) -> Result<Self> {
        shutdown::check()?;
        log_command(command);
        command.stderr(Stdio::piped());
        #[cfg(unix)]
        new_session(command);
        let mut child = command.spawn().context("Could not run git")?;
        #[cfg(unix)]
        let watcher = Watcher::start(child.id() as libc::pid_t);
        let mut pipe = child.stderr.take().context("Missing stderr")?;
        let stderr = thread::spawn(move || {
            let mut bytes = Vec::new();
            // A read error only shortens the diagnostics.
            let _ = pipe.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        Ok(Self {
            subcommand: subcommand(command),
            child,
            stderr,
            #[cfg(unix)]
            watcher,
        })
    }

    fn wait(mut self) -> Result<()> {
        // Ends once every process holding the pipe has closed it, normally by exiting.
        // A Git that closed it early would be unwatched until it exits. That is unlikely
        // enough not to justify `unsafe` code to await the exit without reaping.
        let stderr = self.stderr.join().unwrap_or_default();
        // Stopped before reaping: until then the group's id cannot be reused.
        #[cfg(unix)]
        drop(self.watcher);
        let status = self.child.wait().context("Could not wait for git")?;
        shutdown::check()?;
        check(&self.subcommand, status, &stderr)
    }
}

/// Detaches the command from our process group and terminal: its group can be signalled
/// as a whole, and nothing it runs (such as `ssh`) can stop to prompt on the terminal.
#[cfg(unix)]
fn new_session(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `setsid` is async-signal-safe, as required between fork and exec.
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
}

/// Stops a process group when a shutdown is requested, until dropped.
#[cfg(unix)]
struct Watcher {
    done: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(unix)]
impl Watcher {
    fn start(group: libc::pid_t) -> Self {
        let (done, finished) = mpsc::channel();
        let signal = move |signal| {
            // SAFETY: plain system call. It only fails if the group is already gone.
            unsafe { libc::kill(-group, signal) };
        };
        let thread = thread::spawn(move || {
            while finished.recv_timeout(shutdown::POLL) == Err(RecvTimeoutError::Timeout) {
                if shutdown::requested() {
                    signal(libc::SIGTERM);
                    if finished.recv_timeout(STOP_GRACE) == Err(RecvTimeoutError::Timeout) {
                        signal(libc::SIGKILL);
                    }
                    return;
                }
            }
        });
        Self {
            done: Some(done),
            thread: Some(thread),
        }
    }
}

#[cfg(unix)]
impl Drop for Watcher {
    fn drop(&mut self) {
        // Disconnecting wakes the thread at once.
        self.done = None;
        if let Some(thread) = self.thread.take() {
            // It cannot panic.
            let _ = thread.join();
        }
    }
}

fn check(subcommand: &str, status: ExitStatus, stderr: &str) -> Result<()> {
    let stderr = stderr.trim();
    if status.success() {
        if !stderr.is_empty() {
            log::debug(stderr);
        }
        return Ok(());
    }
    // Also names the signal, e.g. when the kernel kills Git for lack of memory.
    log::debug(format_args!("git {subcommand}: {status}"));
    let lines = stderr.lines().collect::<Vec<_>>();
    let tail = lines[lines.len().saturating_sub(10)..].join("\n");
    bail!("git {subcommand} failed: {tail}")
}

/// The first argument after the global options.
fn subcommand(command: &Command) -> String {
    let mut args = command.get_args();
    while let Some(arg) = args.next() {
        if arg == "-c" || arg == "--git-dir" {
            args.next();
        } else {
            return arg.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn log_command(command: &Command) {
    let args = command
        .get_args()
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>();
    log::debug(format_args!("git {}", args.join(" ")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remote_refs() {
        let state = RefState::parse(
            "ref: refs/heads/main\tHEAD\n11\tHEAD\n11\trefs/heads/main\n\
             22\trefs/tags/v1\n11\trefs/tags/v1^{}\n",
        );
        assert_eq!(state.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(state.refs.len(), 2);
        assert_eq!(state.refs["refs/tags/v1"], "22");

        let mut moved = state.clone();
        moved.head = None;
        assert_ne!(state.fingerprint(), moved.fingerprint());
        assert_eq!(RefState::parse(""), RefState::default());
    }

    #[test]
    fn askpass_answers_only_the_expected_origin() {
        let token = Secret::new("askpass-unit-token".into());
        let answer =
            |prompt: &str| answer_prompt(prompt, "https://github.com", "user", &token).ok();
        assert_eq!(
            answer("Username for 'https://github.com': ").as_deref(),
            Some("user")
        );
        assert_eq!(
            answer("Password for 'https://user@github.com': ").as_deref(),
            Some("askpass-unit-token")
        );
        for prompt in [
            "Password for 'https://user@evil.example': ",
            "Password for 'http://user@github.com': ",
            "Password for 'https://github.com@evil.example': ",
            "Password for 'https://github.com.evil.example/': ",
            "Something 'https://github.com': ",
            "",
        ] {
            assert_eq!(answer(prompt), None, "{prompt}");
        }
    }
}
