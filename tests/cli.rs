//! End-to-end tests against local Git repositories and a loopback HTTP server.

use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
    thread,
};
use tempfile::TempDir;

const TOKEN: &str = "integration-token-0123456789";
/// base64("x-access-token:" + TOKEN)
const BASIC: &str = "eC1hY2Nlc3MtdG9rZW46aW50ZWdyYXRpb24tdG9rZW4tMDEyMzQ1Njc4OQ==";
/// A second token, which only reaches the organization's repositories.
const ORG_TOKEN: &str = "organization-token-9876543210";
/// base64("x-access-token:" + ORG_TOKEN)
const ORG_BASIC: &str = "eC1hY2Nlc3MtdG9rZW46b3JnYW5pemF0aW9uLXRva2VuLTk4NzY1NDMyMTA=";
const SECRETS: [&str; 4] = [TOKEN, BASIC, ORG_TOKEN, ORG_BASIC];

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(fixture.destination()).unwrap();
        // A storing helper must never receive the token.
        fs::write(
            fixture.path("gitconfig"),
            format!(
                "[user]\nname = Test\nemail = test@example.com\n[init]\ndefaultBranch = main\n\
                 [credential]\nhelper = store --file='{0}'\n\
                 [credential \"http://127.0.0.1:*\"]\nhelper = store --file='{0}'\n",
                slashes(&fixture.path("stored-credentials"))
            ),
        )
        .unwrap();
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn destination(&self) -> PathBuf {
        self.path("disk")
    }

    fn mirror(&self, host: &str, repo: &str) -> PathBuf {
        self.destination()
            .join("mirrors")
            .join(host)
            .join(format!("{repo}.git"))
    }

    fn bundles(&self, repo: &str) -> Vec<PathBuf> {
        let dir = self.destination().join("bundles").join("local").join(repo);
        let mut files = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|e| e == "bundle"))
            .collect::<Vec<_>>();
        files.sort();
        files
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", self.path("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn remote(&self, repo: &str) -> PathBuf {
        self.path("remotes").join(format!("{repo}.git"))
    }

    fn create_remote(&self, repo: &str) {
        let path = self.remote(repo);
        fs::create_dir_all(&path).unwrap();
        self.git(&path, &["init", "--quiet", "--bare"]);
    }

    /// Adds a commit to `branch` and returns its id.
    fn commit(&self, repo: &str, branch: &str, message: &str) -> String {
        let clone = tempfile::tempdir_in(self.dir.path()).unwrap();
        let work = clone.path();
        let remote = self.remote(repo);
        self.git(work, &["clone", "--quiet", remote.to_str().unwrap(), "."]);
        self.git(work, &["checkout", "--quiet", "-B", branch]);
        fs::write(work.join("file.txt"), message).unwrap();
        self.git(work, &["add", "."]);
        self.git(work, &["commit", "--quiet", "-m", message]);
        self.git(work, &["push", "--quiet", "origin", branch]);
        self.git(work, &["rev-parse", "HEAD"])
    }

    fn configure(&self, github: &str, backup: &str) {
        fs::write(
            self.path("config.toml"),
            format!(
                "[github]\n{github}\n[backup]\n{backup}\n\
                 [destination]\npath = \"{}\"\nwait_secs = 0\n",
                slashes(&self.destination())
            ),
        )
        .unwrap();
    }

    /// Selects repositories served from the local file system.
    fn configure_local(&self, repos: &[&str], backup: &str) {
        let remotes = slashes(&self.path("remotes"));
        self.configure(
            &format!(
                "web_url = \"file:///{}\"\nrepos = {repos:?}",
                remotes.trim_start_matches('/')
            ),
            backup,
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_token(args, None)
    }

    fn run_with_token(&self, args: &[&str], token: Option<&str>) -> Output {
        self.command(args, token).output().unwrap()
    }

    fn command(&self, args: &[&str], token: Option<&str>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ferribak"));
        command
            .arg("--config")
            .arg(self.path("config.toml"))
            .args(args)
            .env("GIT_CONFIG_GLOBAL", self.path("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1");
        for name in [
            "FERRIBAK_GITHUB_TOKEN",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "http_proxy",
            "HTTP_PROXY",
            "all_proxy",
            "ALL_PROXY",
        ] {
            command.env_remove(name);
        }
        if let Some(token) = token {
            command.env("FERRIBAK_GITHUB_TOKEN", token);
        }
        command
    }

    fn init(&self) {
        assert_code(&self.run(&["init"]), 0);
    }

    #[track_caller]
    fn run_json(&self, code: i32) -> Value {
        let output = self.run(&["run", "--json"]);
        assert_code(&output, code);
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn slashes(path: &Path) -> String {
    path.to_str().unwrap().replace('\\', "/")
}

#[track_caller]
fn assert_code(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_no_token(output: &Output) {
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(SECRETS.iter().all(|s| !text.contains(s)), "{text}");
    }
}

fn assert_tree_has_no_token(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_tree_has_no_token(&path);
        } else {
            let bytes = fs::read(&path).unwrap();
            for secret in SECRETS {
                assert!(
                    !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                    "{}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn fbk_is_an_alias_of_ferribak() {
    let stdout = |binary: &str, arg: &str| {
        let output = Command::new(binary).arg(arg).output().unwrap();
        assert_code(&output, 0);
        String::from_utf8(output.stdout).unwrap()
    };
    let ferribak = env!("CARGO_BIN_EXE_ferribak");
    let fbk = env!("CARGO_BIN_EXE_fbk");

    // Usage shows the name typed; the version still names the program.
    let suffix = std::env::consts::EXE_SUFFIX;
    assert!(stdout(fbk, "--help").contains(&format!("Usage: fbk{suffix} ")));
    assert_eq!(stdout(fbk, "--version"), stdout(ferribak, "--version"));
    assert_eq!(stdout(fbk, "config"), stdout(ferribak, "config"));
}

#[test]
fn backs_up_updates_and_rotates() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "keep_last = 2");
    fixture.init();

    let report = fixture.run_json(0);
    assert_eq!(report["status"], "success");
    assert_eq!(report["repos"][0]["status"], "updated");
    assert_eq!(fixture.bundles("me/one").len(), 1);

    let report = fixture.run_json(0);
    assert_eq!(report["repos"][0]["status"], "unchanged");
    assert_eq!(fixture.bundles("me/one").len(), 1);

    fixture.commit("me/one", "main", "second");
    fixture.run_json(0);
    let tip = fixture.commit("me/one", "main", "third");
    let report = fixture.run_json(0);
    assert_eq!(report["repos"][0]["rotated"], 1);

    let mirror = fixture.mirror("local", "me/one");
    assert_eq!(fixture.git(&mirror, &["rev-parse", "main"]), tip);
    let bundles = fixture.bundles("me/one");
    assert_eq!(bundles.len(), 2);

    // The newest bundle restores on its own.
    let bundle = bundles[1].to_str().unwrap();
    fixture.git(
        fixture.dir.path(),
        &["clone", "--quiet", bundle, "restored"],
    );
    let restored = fixture.path("restored");
    assert_eq!(fixture.git(&restored, &["rev-parse", "HEAD"]), tip);
    assert_eq!(
        fs::read_to_string(restored.join("file.txt")).unwrap(),
        "third"
    );
    let scratch = fixture.destination().join(".ferribak").join("tmp");
    assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
}

#[test]
fn mirror_follows_deleted_branches_and_default_branch() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.commit("me/one", "topic", "topic");
    fixture.configure_local(&["me/one"], "mode = \"mirror\"");
    fixture.init();
    fixture.run_json(0);

    let remote = fixture.remote("me/one");
    fixture.git(&remote, &["branch", "-D", "topic"]);
    fixture.git(&remote, &["branch", "topic/nested", "main"]);
    fixture.git(
        &remote,
        &["symbolic-ref", "HEAD", "refs/heads/topic/nested"],
    );
    fixture.run_json(0);

    let mirror = fixture.mirror("local", "me/one");
    assert_eq!(
        fixture.git(&mirror, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main\nrefs/heads/topic/nested"
    );
    assert_eq!(
        fixture.git(&mirror, &["symbolic-ref", "HEAD"]),
        "refs/heads/topic/nested"
    );
    assert!(fixture.bundles("me/one").is_empty());
}

#[test]
fn bundle_mode_keeps_no_mirror() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "mode = \"bundle\"");
    fixture.init();
    assert_eq!(fixture.run_json(0)["repos"][0]["status"], "updated");
    assert_eq!(fixture.run_json(0)["repos"][0]["status"], "unchanged");
    assert_eq!(fixture.bundles("me/one").len(), 1);
    assert!(!fixture.destination().join("mirrors").exists());
}

#[test]
fn one_failure_does_not_stop_the_others() {
    let fixture = Fixture::new();
    fixture.create_remote("me/good");
    fixture.commit("me/good", "main", "first");
    fixture.create_remote("me/empty");
    fixture.configure_local(&["me/absent", "me/empty", "me/good"], "");
    fixture.init();

    let report = fixture.run_json(1);
    assert_eq!(report["status"], "partial_failure");
    assert_eq!(report["repos"][0]["status"], "failed");
    assert_eq!(report["repos"][1]["status"], "empty");
    assert_eq!(report["repos"][2]["status"], "updated");

    let output = fixture.run(&["run", "--repo", "ME/good"]);
    assert_code(&output, 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout).lines().count(), 1);
    assert_code(&fixture.run(&["run", "--repo", "me/other"]), 2);
}

#[test]
fn keeps_the_backup_when_the_remote_is_emptied() {
    for mode in ["both", "bundle"] {
        let fixture = Fixture::new();
        fixture.create_remote("me/one");
        fixture.commit("me/one", "main", "first");
        fixture.configure_local(&["me/one"], &format!("mode = \"{mode}\""));
        fixture.init();
        fixture.run_json(0);

        fixture.git(
            &fixture.remote("me/one"),
            &["update-ref", "-d", "refs/heads/main"],
        );
        fixture.run_json(1);
        assert_eq!(fixture.bundles("me/one").len(), 1);
        if mode == "both" {
            let mirror = fixture.mirror("local", "me/one");
            fixture.git(&mirror, &["rev-parse", "--verify", "main"]);
        }
    }
}

#[test]
fn retries_a_failed_rotation_while_unchanged() {
    for mode in ["both", "bundle"] {
        let fixture = Fixture::new();
        fixture.create_remote("me/one");
        fixture.commit("me/one", "main", "first");
        fixture.configure_local(&["me/one"], &format!("mode = \"{mode}\"\nkeep_last = 1"));
        fixture.init();
        fixture.run_json(0);

        // A directory in place of the old bundle cannot be deleted as a file.
        let old = fixture.bundles("me/one")[0].clone();
        fs::remove_file(&old).unwrap();
        fs::create_dir(&old).unwrap();
        fixture.commit("me/one", "main", "second");
        let report = fixture.run_json(1);
        let error = report["repos"][0]["error"].as_str().unwrap();
        assert!(error.contains("was stored, but rotation failed"), "{error}");
        // What was stored before the failure is still reported.
        assert!(report["repos"][0]["snapshot"].is_string());
        assert_eq!(
            report["repos"][0]["changes"]["branches"]["updated"]["count"],
            1
        );
        // Still failing, and still reported, although nothing changed.
        fixture.run_json(1);

        fs::remove_dir(&old).unwrap();
        let report = fixture.run_json(0);
        assert_eq!(report["repos"][0]["status"], "unchanged");
        assert_eq!(report["repos"][0]["rotated"], 1);
        assert!(!old.with_extension("json").exists());
        assert_eq!(fixture.bundles("me/one").len(), 1);
    }
}

/// Windows cannot use `dot.` as a directory name; other systems can.
#[test]
fn names_ending_in_a_dot_behave_alike_in_every_mode() {
    for mode in ["mirror", "bundle", "both"] {
        let fixture = Fixture::new();
        fixture.create_remote("me/dot.");
        fixture.commit("me/dot.", "main", "first");
        fixture.configure_local(&["me/dot."], &format!("mode = \"{mode}\""));
        fixture.init();
        fixture.run_json(if cfg!(windows) { 1 } else { 0 });
    }
}

#[test]
fn verify_ignores_directories_that_are_not_mirrors() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "mode = \"mirror\"");
    fixture.init();
    fixture.run_json(0);
    let owner = fixture
        .destination()
        .join("mirrors")
        .join("local")
        .join("me");
    fs::create_dir(owner.join("stray")).unwrap();
    fs::create_dir(owner.join(".git")).unwrap();

    let output = fixture.run(&["verify", "--json"]);
    assert_code(&output, 0);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["items"].as_array().unwrap().len(), 1);
}

#[test]
fn verify_detects_damaged_and_missing_bundles() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "");
    fixture.init();
    fixture.run_json(0);
    assert_code(&fixture.run(&["verify"]), 0);

    let bundle = &fixture.bundles("me/one")[0];
    let mut bytes = fs::read(bundle).unwrap();
    let position = bytes.len() - 30;
    bytes[position] ^= 0xff;
    fs::write(bundle, bytes).unwrap();
    let check = || {
        let output = fixture.run(&["verify", "--json"]);
        assert_code(&output, 1);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["items"][0]["ok"], true);
        assert_eq!(report["items"][1]["ok"], false);
    };
    check();

    fs::remove_file(bundle).unwrap();
    check();
    // The next run replaces the missing snapshot.
    assert_eq!(fixture.run_json(0)["repos"][0]["status"], "updated");
    assert_eq!(fixture.bundles("me/one").len(), 1);
}

#[test]
fn fatal_errors_use_exit_code_2() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    assert_code(&fixture.run(&["run"]), 2);

    fixture.configure_local(&["me/one"], "");
    let output = fixture.run(&["run", "--json"]);
    assert_code(&output, 2);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["status"], "fatal");
    // An unmounted disk leaves an empty mount point, which must stay empty.
    assert_eq!(fs::read_dir(fixture.destination()).unwrap().count(), 0);

    fixture.init();
    let lock = File::create(fixture.destination().join(".ferribak").join("lock")).unwrap();
    lock.lock().unwrap();
    let output = fixture.run(&["run"]);
    assert_code(&output, 2);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Another ferribak process"));
    drop(lock);
    assert_code(&fixture.run(&["run"]), 0);
}

/// As after a terminal hang-up: diagnostics are lost, but the run carries on.
#[test]
fn a_closed_stderr_does_not_stop_the_run() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "");
    fixture.init();

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = fixture
        .command(&["--debug", "run"], None)
        .stderr(writer)
        .output()
        .unwrap();

    assert_code(&output, 0);
    assert_eq!(fixture.bundles("me/one").len(), 1);
}

#[test]
fn debug_explains_the_run_on_stderr_only() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fs::write(fixture.path("token"), TOKEN).unwrap();
    // Serves the API request that validates the token.
    let server = Server::start(fixture.path("remotes"));
    let remotes = slashes(&fixture.path("remotes"));
    fixture.configure(
        &format!(
            "api_url = \"{}/api\"\nweb_url = \"file:///{}\"\n\
             repos = [\"me/one\", \"me/absent\"]\ntoken_file = \"{}\"",
            server.url,
            remotes.trim_start_matches('/'),
            slashes(&fixture.path("token"))
        ),
        "mode = \"bundle\"",
    );
    fixture.init();

    let run = || {
        let output = fixture.run(&["--debug", "run", "--json"]);
        assert_code(&output, 1);
        assert_no_token(&output);
        serde_json::from_slice::<Value>(&output.stdout).unwrap();
        String::from_utf8(output.stderr).unwrap()
    };
    let first = run();
    for expected in [
        "debug: configuration: ",
        "debug: destination: ",
        "backup mode: Bundle",
        "debug: using the token from token_file ",
        "debug: git ls-remote: exit",
        "debug: me/one: no snapshot of the current refs; creating one",
    ] {
        assert!(first.contains(expected), "{expected}\n{first}");
    }
    assert!(run().contains("debug: me/one: unchanged since the latest snapshot; skipping"));
}

#[test]
fn misplaced_token_is_not_printed() {
    let fixture = Fixture::new();
    // An unknown key, and a string where a list belongs.
    for key in ["token", "token_files"] {
        fixture.configure(&format!("{key} = \"{TOKEN}\""), "");
        let output = fixture.run(&["run", "--json"]);
        assert_code(&output, 2);
        assert_no_token(&output);
    }
}

#[test]
fn authenticates_over_http_without_leaking_the_token() {
    let fixture = Fixture::new();
    for repo in ["me/one", "me/fork", "me/skip-this", "me/two"] {
        fixture.create_remote(repo);
        fixture.commit(repo, "main", repo);
        // Lets a static file server act as a Git remote.
        fixture.git(&fixture.remote(repo), &["update-server-info"]);
    }
    let server = Server::start(fixture.path("remotes"));
    fixture.configure(
        &format!(
            "api_url = \"{0}/api\"\nweb_url = \"{0}\"\n\
             [github.discovery]\nenabled = true\nexclude = [\"*/skip-*\"]",
            server.url
        ),
        "",
    );
    fixture.init();
    // Many users rewrite HTTPS to SSH, which would bypass the token.
    writeln!(
        File::options()
            .append(true)
            .open(fixture.path("gitconfig"))
            .unwrap(),
        "[url \"ssh://git@rewritten.invalid/\"]\ninsteadOf = {}/",
        server.url
    )
    .unwrap();

    let output = fixture.run_with_token(&["list"], Some(TOKEN));
    assert_code(&output, 0);
    assert_eq!(output.stdout, b"me/one\nme/two\n");

    // Git's own HTTP tracing must keep the credentials redacted.
    let output = fixture
        .command(&["--debug", "run", "--json"], Some(TOKEN))
        .env("GIT_TRACE_CURL", "1")
        .env("GIT_CURL_VERBOSE", "1")
        .env("GIT_TRACE_REDACT", "0")
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert_no_token(&output);
    assert!(String::from_utf8_lossy(&output.stderr).contains("Authorization: Basic <redacted>"));
    let host = server.url.trim_start_matches("http://").replace(':', "_");
    let mirror = fixture.mirror(&host, "me/two");
    assert_eq!(
        fixture.git(&mirror, &["log", "-1", "--format=%s", "main"]),
        "me/two"
    );
    assert_tree_has_no_token(&fixture.destination());
    assert!(!fixture.path("stored-credentials").exists());
    assert!(server.saw(&format!("Basic {BASIC}")));

    for command in ["list", "run"] {
        let output = fixture.run_with_token(&[command], Some("wrong-token-987"));
        assert_code(&output, 2);
        assert!(!String::from_utf8_lossy(&output.stderr).contains("wrong-token-987"));
    }
    assert_code(&fixture.run(&["list"]), 2);
}

/// Remotes for both tokens, and a configuration that reads the second one from a file.
fn two_tokens(github: &str) -> (Fixture, Server) {
    let fixture = Fixture::new();
    for repo in ["me/one", "me/two", "org/app"] {
        fixture.create_remote(repo);
        fixture.commit(repo, "main", repo);
        fixture.git(&fixture.remote(repo), &["update-server-info"]);
    }
    let server = Server::start(fixture.path("remotes"));
    fs::write(fixture.path("org-token"), ORG_TOKEN).unwrap();
    // The same token as the environment's, which must not be used twice.
    fs::write(fixture.path("duplicate"), TOKEN).unwrap();
    fixture.configure(
        &format!(
            "api_url = \"{0}/api\"\nweb_url = \"{0}\"\n\
             token_files = [\"{1}\", \"{2}\"]\n{github}",
            server.url,
            slashes(&fixture.path("duplicate")),
            slashes(&fixture.path("org-token")),
        ),
        "",
    );
    fixture.init();
    (fixture, server)
}

#[test]
fn discovers_with_several_tokens_without_duplicates_or_leaks() {
    let (fixture, server) = two_tokens(
        "[github.discovery]\nenabled = true\naffiliation = [\"owner\", \"organization_member\"]\nexclude = [\"*/skip-*\"]",
    );

    let output = fixture.run_with_token(&["list"], Some(TOKEN));
    assert_code(&output, 0);
    assert_eq!(output.stdout, b"me/one\nme/two\norg/app\n");

    let output = fixture
        .command(&["--debug", "run", "--json"], Some(TOKEN))
        .env("GIT_TRACE_CURL", "1")
        .env("GIT_TRACE_REDACT", "0")
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert_no_token(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["repos"].as_array().unwrap().len(), 3);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("&affiliation=owner,organization_member&"));
    assert_eq!(stderr.matches("debug: using the token from ").count(), 2);
    let host = server.url.trim_start_matches("http://").replace(':', "_");
    for repo in ["me/one", "me/two", "org/app"] {
        let mirror = fixture.mirror(&host, repo);
        assert_eq!(
            fixture.git(&mirror, &["log", "-1", "--format=%s", "main"]),
            repo
        );
        let bundles = fixture.destination().join("bundles").join(&host).join(repo);
        // One bundle and its manifest.
        assert_eq!(fs::read_dir(bundles).unwrap().count(), 2);
    }
    assert_tree_has_no_token(&fixture.destination());
    assert!(!fixture.path("stored-credentials").exists());
}

#[test]
fn picks_a_token_for_each_configured_repository() {
    let (fixture, server) = two_tokens("repos = [\"me/one\", \"org/app\", \"org/absent\"]");

    let output = fixture.run_with_token(&["--debug", "run", "--json"], Some(TOKEN));
    // A repository no token can see fails alone.
    assert_code(&output, 1);
    assert_no_token(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["repos"][0]["status"], "updated");
    assert_eq!(report["repos"][1]["status"], "failed");
    assert_eq!(report["repos"][2]["status"], "updated");
    assert!(String::from_utf8_lossy(&output.stderr).contains("no token can see org/absent"));
    assert!(server.saw(&format!("Basic {ORG_BASIC}")));
}

#[test]
fn an_unusable_additional_token_is_fatal_and_not_printed() {
    let (fixture, _server) = two_tokens("[github.discovery]\nenabled = true");
    fs::write(fixture.path("org-token"), "revoked-token-555").unwrap();

    let output = fixture.run_with_token(&["run", "--json"], Some(TOKEN));
    assert_code(&output, 2);
    assert_no_token(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = report["error"].as_str().unwrap();
    for expected in [
        "HTTP 401",
        "org-token",
        "FERRIBAK_GITHUB_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "github.token_file",
        "github.token_files",
    ] {
        assert!(error.contains(expected), "{expected}: {error}");
    }
    assert!(!String::from_utf8_lossy(&output.stderr).contains("revoked-token-555"));

    fs::remove_file(fixture.path("org-token")).unwrap();
    let output = fixture.run_with_token(&["list"], Some(TOKEN));
    assert_code(&output, 2);
    assert_no_token(&output);
}

/// Serves `/user/repos`, `/repos/OWNER/NAME` and static files, all behind authentication.
/// Each of the two tokens reaches only its own repositories.
struct Server {
    url: String,
    credentials: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let credentials = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&credentials);
        thread::spawn(move || {
            for stream in listener.incoming() {
                // Clients may disconnect early; the test's assertions decide the outcome.
                let _ = serve(stream.unwrap(), &root, &log);
            }
        });
        Self { url, credentials }
    }

    fn saw(&self, credential: &str) -> bool {
        self.credentials
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == credential)
    }
}

fn serve(mut stream: TcpStream, root: &Path, log: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("authorization")
        {
            authorization = value.trim().to_owned();
        }
    }
    log.lock().unwrap().push(authorization.clone());
    let target = request.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let repo = |name: &str, fork: bool| {
        format!("{{\"full_name\":\"me/{name}\",\"fork\":{fork},\"archived\":false}}")
    };

    let (status, headers, body) = if path.starts_with("/api/") {
        let organization = authorization == format!("Bearer {ORG_TOKEN}");
        if !organization && authorization != format!("Bearer {TOKEN}") {
            ("401 Unauthorized", "", Vec::new())
        } else if let Some(name) = path.strip_prefix("/api/repos/") {
            if name != "org/absent" && name.starts_with("org/") == organization {
                ("200 OK", "", b"{}".to_vec())
            } else {
                ("404 Not Found", "", Vec::new())
            }
        } else if organization {
            // `Me/Two` is shared with the other token, in another case.
            let body = format!(
                "[{{\"full_name\":\"org/app\",\"fork\":false,\"archived\":false}},{}]",
                repo("two", false).replace("me/two", "Me/Two")
            );
            ("200 OK", "", body.into_bytes())
        } else if query.ends_with("&page=2") {
            let body = format!("[{},{}]", repo("two", false), repo("skip-this", false));
            ("200 OK", "", body.into_bytes())
        } else {
            let body = format!("[{},{}]", repo("one", false), repo("fork", true));
            let next = "Link: <http://elsewhere.invalid/>; rel=\"next\"\r\n";
            ("200 OK", next, body.into_bytes())
        }
    } else if authorization
        != format!(
            "Basic {}",
            if path.starts_with("/org/") {
                ORG_BASIC
            } else {
                BASIC
            }
        )
    {
        let challenge = "WWW-Authenticate: Basic realm=\"git\"\r\n";
        ("401 Unauthorized", challenge, Vec::new())
    } else {
        match fs::read(root.join(path.trim_start_matches('/'))) {
            Ok(body) => ("200 OK", "", body),
            Err(_) => ("404 Not Found", "", Vec::new()),
        }
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}

/// `lock` empties the scratch directory, which only ferribak writes to. Nothing else goes.
#[test]
fn run_clears_stale_staging_files_and_keeps_orphaned_bundles() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "");
    fixture.init();
    fixture.run_json(0);

    let metadata = fixture.destination().join(".ferribak");
    // A new process numbers from 0, so it would never overwrite a high number.
    let stale = metadata.join("tmp").join("staged-41.partial");
    fs::write(&stale, "partial").unwrap();
    let orphan = fixture.bundles("me/one")[0].with_file_name("0.bundle");
    let kept = [
        orphan,
        metadata.join("staged-1.partial"),
        fixture.destination().join("staged-2.partial"),
        fixture.mirror("local", "me/one").join("stale.lock"),
    ];
    for path in &kept {
        fs::write(path, "keep").unwrap();
    }

    // Without the lock, nothing is touched.
    let lock = File::create(metadata.join("lock")).unwrap();
    lock.lock().unwrap();
    assert_code(&fixture.run(&["run"]), 2);
    assert!(stale.exists());
    drop(lock);

    fixture.run_json(0);
    assert!(!stale.exists());
    // The orphan is reported, never deleted.
    assert_code(&fixture.run(&["verify"]), 1);
    for path in &kept {
        assert!(path.exists(), "{}", path.display());
    }
}

#[cfg(unix)]
mod signals {
    use super::*;
    use std::{
        io::Read,
        process::{Child, Stdio},
        sync::mpsc::{self, Receiver},
        time::{Duration, Instant},
    };

    const PATIENCE: Duration = Duration::from_secs(30);

    /// Serves static files from `root`, but never answers a request whose path contains
    /// `stall`; that connection is handed to the test instead.
    fn stalling_server(root: PathBuf, stall: &'static str) -> (String, Receiver<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, stalled) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let target = request.split_whitespace().nth(1).unwrap_or("/");
                let path = target.split('?').next().unwrap();
                if path.contains(stall) {
                    let _ = sender.send(stream);
                    continue;
                }
                let (status, body) = match fs::read(root.join(path.trim_start_matches('/'))) {
                    Ok(body) => ("200 OK", body),
                    Err(_) => ("404 Not Found", Vec::new()),
                };
                // Git may disconnect early.
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .and_then(|()| stream.write_all(&body));
            }
        });
        (url, stalled)
    }

    fn spawn(fixture: &Fixture, args: &[&str], token: Option<&str>) -> Child {
        fixture
            .command(args, token)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// Sends `signal` and expects a prompt exit.
    fn stop(mut child: Child, signal: libc::c_int) -> Output {
        // SAFETY: plain system call on our own, not yet reaped, child.
        assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if started.elapsed() > PATIENCE {
                child.kill().unwrap();
                panic!("the signal did not stop ferribak");
            }
            thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }

    /// Returns once the client has gone, which shows that no Git helper was orphaned.
    fn assert_disconnected(mut connection: TcpStream) {
        connection.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut rest = Vec::new();
        if let Err(error) = connection.read_to_end(&mut rest) {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset, "{error}");
        }
    }

    #[test]
    fn a_signal_during_a_clone_stops_the_run_and_keeps_earlier_backups() {
        for (signal, name) in [
            (libc::SIGTERM, "SIGTERM"),
            (libc::SIGINT, "SIGINT"),
            (libc::SIGHUP, "SIGHUP"),
            (libc::SIGQUIT, "SIGQUIT"),
        ] {
            let fixture = Fixture::new();
            for repo in ["me/one", "me/three", "me/two"] {
                fixture.create_remote(repo);
                fixture.commit(repo, "main", repo);
                fixture.git(&fixture.remote(repo), &["update-server-info"]);
            }
            let (url, stalled) = stalling_server(fixture.path("remotes"), "three.git/objects/");
            fixture.configure(
                &format!("web_url = \"{url}\"\nrepos = [\"me/one\", \"me/three\", \"me/two\"]"),
                "",
            );
            fixture.init();

            // Repositories run in name order: one, three, two.
            let child = spawn(&fixture, &["run", "--json"], None);
            let connection = stalled.recv_timeout(PATIENCE).unwrap();
            let output = stop(child, signal);
            assert_code(&output, 2);
            assert_disconnected(connection);

            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["status"], "interrupted");
            assert_eq!(report["exit_code"], 2);
            assert_eq!(
                report["error"],
                format!("Interrupted by {name}: 2 of 3 repositories not backed up")
            );
            assert_eq!(report["repos"].as_array().unwrap().len(), 1);
            assert_eq!(report["repos"][0]["repo"], "me/one");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!stderr.contains("me/two"), "{stderr}");

            let host = url.trim_start_matches("http://").replace(':', "_");
            assert!(!fixture.mirror(&host, "me/three").exists());
            // The lock is free and the earlier backup is intact.
            assert_code(&fixture.run(&["verify"]), 0);
            let history = fixture.run(&["history", "--json"]);
            assert_code(&history, 0);
            let history: Value = serde_json::from_slice(&history.stdout).unwrap();
            assert_eq!(history["runs"][0]["complete"], false);
            assert_eq!(history["runs"][0]["repos"][0]["repo"], "me/one");
        }
    }

    #[test]
    fn a_signal_stops_waiting_for_the_api_and_for_the_disk() {
        let fixture = Fixture::new();
        fs::write(fixture.path("token"), TOKEN).unwrap();
        let (url, stalled) = stalling_server(fixture.path("remotes"), "/api/");
        fixture.configure(
            &format!("api_url = \"{url}/api\"\nrepos = [\"me/one\"]"),
            "",
        );
        let child = spawn(&fixture, &["run", "--json"], Some(TOKEN));
        let _connection = stalled.recv_timeout(PATIENCE).unwrap();
        let output = stop(child, libc::SIGTERM);
        assert_code(&output, 2);
        assert_no_token(&output);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], "interrupted");
        assert_eq!(report["error"], "Interrupted by SIGTERM");

        // Not initialized, so `verify` waits for it.
        fixture.configure_local(&["me/one"], "");
        let config = fs::read_to_string(fixture.path("config.toml")).unwrap();
        fs::write(
            fixture.path("config.toml"),
            config.replace("wait_secs = 0", "wait_secs = 3600"),
        )
        .unwrap();
        let mut child = spawn(&fixture, &["verify"], None);
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        assert!(line.starts_with("Waiting for"), "{line}");
        assert_code(&stop(child, libc::SIGTERM), 2);
    }

    /// A helper that ignores SIGTERM is killed, and the half-written bundle is discarded.
    #[test]
    fn a_stubborn_git_is_killed_while_bundling_and_leaves_no_snapshot() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        fixture.create_remote("me/one");
        fixture.commit("me/one", "main", "first");
        fixture.configure_local(&["me/one"], "");
        fixture.init();
        fixture.run_json(0);
        let earlier = fixture.bundles("me/one");
        fixture.commit("me/one", "main", "second");

        let bin = fixture.path("bin");
        fs::create_dir(&bin).unwrap();
        let started = fixture.path("bundling");
        let path = std::env::var("PATH").unwrap();
        fs::write(
            bin.join("git"),
            format!(
                "#!/bin/sh\ncase \" $* \" in *\" bundle create \"*)\n  \
                 trap '' TERM; echo partial; : > '{}'; sleep 600 ;;\nesac\n\
                 PATH='{path}' exec git \"$@\"\n",
                started.display()
            ),
        )
        .unwrap();
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
        // A test forking while the script was being written can leave it "text file busy".
        let waiting = Instant::now();
        while Command::new(bin.join("git"))
            .arg("--version")
            .output()
            .is_err()
        {
            assert!(waiting.elapsed() < PATIENCE, "the fake git cannot be run");
            thread::sleep(Duration::from_millis(20));
        }

        let child = fixture
            .command(&["run"], None)
            .env("PATH", format!("{}:{path}", bin.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let waiting = Instant::now();
        while !started.exists() {
            assert!(waiting.elapsed() < PATIENCE, "Git never started bundling");
            thread::sleep(Duration::from_millis(20));
        }
        let output = stop(child, libc::SIGTERM);
        assert_code(&output, 2);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Interrupted by SIGTERM: 1 of 1 repositories not backed up"),
            "{stdout}"
        );
        assert_eq!(fixture.bundles("me/one"), earlier);
        let scratch = fixture.destination().join(".ferribak").join("tmp");
        assert_eq!(fs::read_dir(scratch).unwrap().count(), 0);
        assert_code(&fixture.run(&["verify"]), 0);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn run_lists_every_repository_that_was_not_unchanged() {
    let fixture = Fixture::new();
    for repo in ["me/empty", "me/moving", "me/still"] {
        fixture.create_remote(repo);
    }
    fixture.commit("me/moving", "main", "first");
    fixture.commit("me/still", "main", "first");
    fixture.configure_local(&["me/absent", "me/empty", "me/moving", "me/still"], "");
    fixture.init();

    let output = fixture.run(&["run"]);
    assert_code(&output, 1);
    let text = stdout(&output);
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "4 repositories: 2 updated, 0 unchanged, 1 empty, 1 failed; \
             2 snapshots added, 0 rotated out",
            "new: me/moving, me/still",
            "empty: me/empty",
            "failed: me/absent",
        ]
    );

    fixture.commit("me/moving", "main", "second");
    let output = fixture.run(&["run"]);
    assert_code(&output, 1);
    let text = stdout(&output);
    assert!(
        text.contains("\nupdated: me/moving (branches: ~main)\n"),
        "{text}"
    );
    assert!(!text.contains("me/still"), "{text}");
    // Each status follows its repository on stderr.
    let progress = String::from_utf8_lossy(&output.stderr);
    for expected in [
        "[1/4] me/absent\n",
        "  -> failed\n",
        "[2/4] me/empty\n  -> empty\n",
        "[3/4] me/moving\n  -> updated: branches: ~main\n",
        "[4/4] me/still\n  -> unchanged\n",
    ] {
        assert!(progress.contains(expected), "{expected}\n{progress}");
    }
}

#[test]
fn reports_ref_changes_in_every_mode() {
    for mode in ["mirror", "bundle", "both"] {
        let fixture = Fixture::new();
        fixture.create_remote("me/one");
        fixture.commit("me/one", "main", "first");
        fixture.commit("me/one", "old", "old");
        let remote = fixture.remote("me/one");
        fixture.git(&remote, &["tag", "v1", "main"]);
        fixture.configure_local(&["me/one"], &format!("mode = \"{mode}\""));
        fixture.init();

        let report = fixture.run_json(0);
        assert_eq!(
            report["repos"][0]["changes"],
            serde_json::json!({ "new_repository": {
                "branches": 2, "tags": 1, "pull_requests": 0, "other_refs": 0
            }}),
            "{mode}"
        );
        assert!(fixture.run_json(0)["repos"][0].get("changes").is_none());

        fixture.git(&remote, &["branch", "-D", "old"]);
        fixture.git(&remote, &["branch", "dev", "main"]);
        fixture.git(&remote, &["symbolic-ref", "HEAD", "refs/heads/dev"]);
        fixture.git(&remote, &["tag", "-d", "v1"]);
        fixture.git(&remote, &["tag", "v2", "main"]);
        fixture.git(&remote, &["update-ref", "refs/pull/1/head", "main"]);
        fixture.commit("me/one", "main", "second");
        let changes = &fixture.run_json(0)["repos"][0]["changes"];
        let one = |name: &str| serde_json::json!({ "count": 1, "names": [name] });
        assert_eq!(
            *changes,
            serde_json::json!({
                "default_branch": { "from": "main", "to": "dev" },
                "branches": { "added": one("dev"), "updated": one("main"), "deleted": one("old") },
                "tags": { "added": one("v2"), "deleted": one("v1") },
                "pull_requests": { "added": one("1/head") },
            }),
            "{mode}"
        );

        // The default branch alone.
        fixture.git(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let output = fixture.run(&["run"]);
        assert_code(&output, 0);
        let text = stdout(&output);
        assert!(
            text.contains("updated: me/one (default branch dev -> main)"),
            "{mode}: {text}"
        );
    }
}

#[test]
fn history_lists_past_runs_offline() {
    for mode in ["mirror", "bundle", "both"] {
        let fixture = Fixture::new();
        fixture.create_remote("me/one");
        fixture.create_remote("me/two");
        fixture.commit("me/one", "main", "first");
        fixture.commit("me/two", "main", "first");
        let backup = format!("mode = \"{mode}\"\nkeep_last = 1");
        fixture.configure_local(&["me/one", "me/two"], &backup);
        fixture.init();

        let output = fixture.run(&["history"]);
        assert_code(&output, 0);
        assert_eq!(stdout(&output), "No matching history\n");

        fixture.run_json(0);
        fixture.run_json(0);
        fixture.commit("me/one", "main", "second");
        fixture.run_json(0);
        // Neither the remotes nor a token are needed, and a running backup is no obstacle.
        fs::remove_dir_all(fixture.path("remotes")).unwrap();
        let lock = File::create(fixture.destination().join(".ferribak").join("lock")).unwrap();
        lock.lock().unwrap();

        let json = |args: &[&str]| {
            let output = fixture.run(&[&["history", "--json"], args].concat());
            assert_code(&output, 0);
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        };
        let numbers = |report: &Value| {
            let runs = report["runs"].as_array().unwrap();
            runs.iter()
                .map(|run| run["run"].clone())
                .collect::<Vec<_>>()
        };
        let all = json(&[]);
        assert_eq!(all["status"], "success");
        assert_eq!(numbers(&all), [3, 2, 1], "{mode}");
        assert_eq!(all["runs"][0]["complete"], true);
        assert_eq!(all["runs"][0]["counts"]["unchanged"], 1);
        assert_eq!(all["runs"][0]["repos"].as_array().unwrap().len(), 1);
        assert_eq!(all["runs"][1]["repos"].as_array().unwrap().len(), 0);
        assert_eq!(
            all["runs"][0]["repos"][0]["changes"]["branches"]["updated"]["names"][0],
            "main"
        );
        assert_eq!(numbers(&json(&["--limit", "1"])), [3]);
        assert_eq!(numbers(&json(&["--limit", "0"])), [3, 2, 1]);
        // The limit counts matching runs.
        let two = json(&["--repo", "ME/Two", "--limit", "1"]);
        assert_eq!(numbers(&two), [1]);
        assert_eq!(two["runs"][0]["repos"].as_array().unwrap().len(), 1);
        assert_eq!(two["runs"][0]["repos"][0]["repo"], "me/two");

        let output = fixture.run(&["history", "--repo", "me/one", "--limit", "1"]);
        assert_code(&output, 0);
        let text = stdout(&output);
        assert!(text.starts_with("run 3, "), "{text}");
        assert!(
            text.ends_with("  updated: me/one (branches: ~main)\n"),
            "{text}"
        );
        assert_code(&fixture.run(&["history", "--repo", "nonsense"]), 2);

        drop(lock);

        // The records are neither mirrors nor orphaned bundles.
        let output = fixture.run(&["verify", "--json"]);
        assert_code(&output, 0);
        assert!(!stdout(&output).contains("history"));

        // A damaged record is reported, and the others are still shown.
        let records = fixture.destination().join(".ferribak").join("history");
        fs::write(records.join("0000000002.json"), "{").unwrap();
        let output = fixture.run(&["history", "--json"]);
        assert_code(&output, 1);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(numbers(&report), [3, 1]);
    }
}

#[test]
fn history_keeps_failures_and_a_failure_to_save_it_is_not_fatal() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/absent", "me/one"], "");
    fixture.init();
    fixture.run_json(1);

    let output = fixture.run(&["history"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("\n  new: me/one\n"), "{text}");
    assert!(
        text.contains("\n  failed: me/absent: git ls-remote failed"),
        "{text}"
    );

    // A file where the directory belongs.
    let records = fixture.destination().join(".ferribak").join("history");
    fs::remove_dir_all(&records).unwrap();
    fs::write(&records, "").unwrap();
    let output = fixture.run(&["run", "--repo", "me/one"]);
    assert_code(&output, 0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("the run history was not saved"), "{stderr}");
}

#[test]
fn history_reads_no_further_than_the_limit() {
    let fixture = Fixture::new();
    fixture.create_remote("me/one");
    fixture.commit("me/one", "main", "first");
    fixture.configure_local(&["me/one"], "");
    fixture.init();
    // me/one changes in runs 1 and 3 only.
    fixture.run_json(0);
    fixture.run_json(0);
    fixture.commit("me/one", "main", "second");
    fixture.run_json(0);
    fixture.run_json(0);

    let check = |args: &[&str], code: i32, expected: &[u64]| {
        let output = fixture.run(&[&["history", "--json"], args].concat());
        assert_code(&output, code);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let numbers = report["runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run["run"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(numbers, expected, "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.contains("Invalid history record"),
            code == 1,
            "{args:?}: {stderr}"
        );
    };
    let corrupt = |name: &str| {
        let records = fixture.destination().join(".ferribak").join("history");
        fs::write(records.join(name), "{").unwrap();
    };

    // An older record is only read, and reported, if it is needed.
    corrupt("0000000001.json");
    check(&["--limit", "1"], 0, &[4]);
    check(&["--limit", "3"], 0, &[4, 3, 2]);
    check(&["--limit", "4"], 1, &[4, 3, 2]);
    check(&["--limit", "0"], 1, &[4, 3, 2]);
    check(&[], 1, &[4, 3, 2]);
    check(&["--repo", "me/one", "--limit", "1"], 0, &[3]);
    check(&["--repo", "me/one", "--limit", "2"], 1, &[3]);

    // An unreadable record does not count towards the limit.
    corrupt("0000000004.json");
    check(&["--limit", "1"], 1, &[3]);
    check(&["--limit", "2"], 1, &[3, 2]);
}
