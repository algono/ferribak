mod changes;
mod cli;
mod config;
mod destination;
mod engine;
mod git;
mod history;
mod log;
mod provider;
mod shutdown;
mod snapshot;

use anyhow::{Result, bail};
use clap::Parser;
use cli::{Cli, Commands};
use config::Config;
use destination::local::{LocalDestination, Lock};
use engine::{CheckReport, Engine, RepoReport, Status};
use history::{Counts, Recorder, Run};
use provider::{Provider, RepoId, github::GitHub};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

const SUCCESS: u8 = 0;
const PARTIAL_FAILURE: u8 = 1;
const FATAL: u8 = 2;
/// Repository names per line in the grouped lists of a summary.
const NAMES_PER_LINE: usize = 5;

fn main() -> ExitCode {
    if let Some(answer) = git::askpass() {
        return match answer {
            Ok(answer) => {
                println!("{answer}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                log::info(format_args!("ferribak: {error:#}"));
                ExitCode::FAILURE
            }
        };
    }
    let cli = Cli::parse();
    if cli.debug {
        log::enable_debug();
    }
    let code = run(&cli).unwrap_or_else(|error| {
        let error_is_interruption = error.is::<shutdown::Interrupted>();
        let error = log::redact(&format!("{error:#}"));
        log::info(format_args!("Error: {error}"));
        if cli.command.json() {
            let status = if error_is_interruption {
                "interrupted"
            } else {
                "fatal"
            };
            let report = json!({ "status": status, "exit_code": FATAL, "error": error });
            // The exit code already reports the failure if stdout is closed.
            let _ = print(&format!("{report:#}"));
        }
        FATAL
    });
    ExitCode::from(code)
}

/// Returns the exit code; errors are always fatal.
fn run(cli: &Cli) -> Result<u8> {
    let path = match &cli.config {
        Some(path) => path.clone(),
        None => config::default_path()?,
    };
    if matches!(cli.command, Commands::Config) {
        print(&path.display().to_string())?;
        return Ok(SUCCESS);
    }
    log::debug(format_args!("configuration: {}", path.display()));
    let config = Arc::new(config::load(&path)?);
    log::debug(format_args!(
        "destination: {} (wait_secs = {}), backup mode: {:?}",
        config.destination.path.display(),
        config.destination.wait_secs,
        config.backup.mode
    ));
    match &cli.command {
        Commands::Config => unreachable!("handled above"),
        Commands::Init => {
            LocalDestination::init(&config.destination.path)?;
            log::info(format_args!(
                "Initialized {}",
                config.destination.path.display()
            ));
            Ok(SUCCESS)
        }
        Commands::List(output) => {
            let mut provider = GitHub::new(&config.github, config::load_tokens(&config.github)?);
            let repos = provider
                .discover()?
                .iter()
                .map(RepoId::to_string)
                .collect::<Vec<_>>();
            print(&if output.json {
                let report = json!({ "status": "success", "exit_code": SUCCESS, "repos": repos });
                format!("{report:#}")
            } else {
                repos.join("\n")
            })?;
            Ok(SUCCESS)
        }
        Commands::Run(args) => {
            shutdown::install();
            git::check_available()?;
            let tokens = config::load_tokens(&config.github)?;
            // Network first: a failure here does not wake the disk.
            let shared = Arc::clone(&config);
            let loaded = tokens.clone();
            let (discovered, routes) = shutdown::unless_interrupted(move || {
                let mut provider = GitHub::new(&shared.github, loaded);
                let repos = provider.discover()?;
                Ok((repos, provider.into_routes()))
            })?;
            let provider = GitHub::new(&config.github, tokens).with_routes(routes);
            let repos = restrict(discovered, &args.repos)?;
            let (destination, _lock) = open_destination(&config)?;
            let mut recorder = Recorder::new(&destination, repos.len());
            let reports = Engine {
                provider: &provider,
                destination: &destination,
                backup: &config.backup,
                scratch: &destination.scratch_dir(),
            }
            .run(&repos, |reports| recorder.progress(reports));
            recorder.finish(&reports);
            if let Some(reason) = shutdown::interrupted()
                && reports.len() < repos.len()
            {
                return report_interrupted(args.output.json, &reason, &reports, repos.len());
            }
            let failed = count(&reports, Status::Failed);
            finish(args.output.json, failed, "repos", json!(reports), || {
                run_summary(&reports)
            })
        }
        Commands::History(args) => {
            let wanted = args
                .repos
                .iter()
                .map(|name| RepoId::parse(name).map(|id| id.key()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(anyhow::Error::msg)?;
            // No lock: nothing is written, and records are replaced atomically, so this
            // also works while a backup is running.
            let wait = Duration::from_secs(config.destination.wait_secs);
            let destination = LocalDestination::open(&config.destination.path, wait)?;
            let (runs, unreadable) = select_runs(history::load(&destination)?, &wanted, args.limit);
            finish(args.output.json, unreadable, "runs", json!(runs), || {
                history_summary(&runs)
            })
        }
        Commands::Verify(output) => {
            shutdown::install();
            git::check_available()?;
            let (destination, _lock) = open_destination(&config)?;
            let reports = engine::verify(&destination, &destination.scratch_dir())?;
            let failed = reports.iter().filter(|report| !report.ok).count();
            finish(output.json, failed, "items", json!(reports), || {
                verify_summary(&reports, failed)
            })
        }
    }
}

fn open_destination(config: &Config) -> Result<(LocalDestination, Lock)> {
    let wait = Duration::from_secs(config.destination.wait_secs);
    let destination = LocalDestination::open(&config.destination.path, wait)?;
    let lock = destination.lock()?;
    Ok((destination, lock))
}

fn restrict(repos: Vec<RepoId>, only: &[String]) -> Result<Vec<RepoId>> {
    if only.is_empty() {
        return Ok(repos);
    }
    let mut wanted = Vec::new();
    for name in only {
        let id = RepoId::parse(name).map_err(anyhow::Error::msg)?;
        if !repos.iter().any(|repo| repo.key() == id.key()) {
            bail!("{id} is not selected by the configuration");
        }
        wanted.push(id.key());
    }
    Ok(repos
        .into_iter()
        .filter(|repo| wanted.contains(&repo.key()))
        .collect())
}

fn count(reports: &[RepoReport], status: Status) -> usize {
    reports
        .iter()
        .filter(|report| report.status == status)
        .count()
}

/// The newest `limit` runs (0 for all) that mention a `wanted` repository (if any is
/// given), and the number of unreadable records met while looking for them.
///
/// `records` come newest first, and none is taken after the last run needed.
fn select_runs(
    records: impl IntoIterator<Item = Result<Run>>,
    wanted: &[(String, String)],
    limit: usize,
) -> (Vec<Run>, usize) {
    let mut runs = Vec::new();
    let mut unreadable = 0;
    for record in records {
        let mut run = match record {
            Ok(run) => run,
            Err(error) => {
                log::info(format_args!("Error: {error:#}"));
                unreadable += 1;
                continue;
            }
        };
        if !wanted.is_empty() {
            run.repos.retain(|report| {
                RepoId::parse(&report.repo).is_ok_and(|id| wanted.contains(&id.key()))
            });
            if run.repos.is_empty() {
                continue;
            }
        }
        runs.push(run);
        // Checked here so that the next record is not even opened. Never true for 0.
        if runs.len() == limit {
            break;
        }
    }
    (runs, unreadable)
}

fn run_summary(reports: &[RepoReport]) -> String {
    let snapshots = reports.iter().filter(|r| r.snapshot.is_some()).count();
    let rotated = reports.iter().map(|r| r.rotated).sum::<usize>();
    let mut text = format!(
        "{} repositories: {}; {snapshots} snapshots added, {rotated} rotated out",
        reports.len(),
        counts_text(&Counts::of(reports)),
    );
    for line in outcome_lines(reports, false) {
        text.push('\n');
        text.push_str(&line);
    }
    text
}

fn history_summary(runs: &[Run]) -> String {
    if runs.is_empty() {
        return "No matching history".into();
    }
    let mut lines = Vec::new();
    for run in runs {
        let incomplete = if run.complete {
            String::new()
        } else {
            format!(" (incomplete: {} repositories selected)", run.selected)
        };
        lines.push(format!(
            "run {}, {}: {}{incomplete}",
            run.run,
            snapshot::format_timestamp(run.started_ms),
            counts_text(&run.counts),
        ));
        for line in outcome_lines(&run.repos, true) {
            lines.push(format!("  {}", line.replace('\n', "\n    ")));
        }
    }
    lines.join("\n")
}

fn counts_text(counts: &Counts) -> String {
    format!(
        "{} updated, {} unchanged, {} empty, {} failed",
        counts.updated, counts.unchanged, counts.empty, counts.failed
    )
}

/// The repositories that were not unchanged. New and empty ones share lines, so that a
/// first run over many repositories stays readable.
fn outcome_lines(reports: &[RepoReport], with_errors: bool) -> Vec<String> {
    let is_new = |report: &&RepoReport| {
        report.status == Status::Updated
            && report
                .changes
                .as_ref()
                .is_some_and(|changes| changes.new_repository.is_some())
    };
    let grouped = |label: &str, names: Vec<&str>| {
        names
            .chunks(NAMES_PER_LINE)
            .map(|chunk| format!("{label}: {}", chunk.join(", ")))
            .collect::<Vec<_>>()
    };
    let with_status = |status: Status| reports.iter().filter(move |report| report.status == status);
    let mut lines = grouped(
        "new",
        reports
            .iter()
            .filter(is_new)
            .map(|report| report.repo.as_str())
            .collect(),
    );
    for report in with_status(Status::Updated).filter(|report| !is_new(report)) {
        let details = report.details().unwrap_or_default();
        lines.push(format!("updated: {} ({details})", report.repo));
    }
    lines.extend(grouped(
        "empty",
        with_status(Status::Empty)
            .map(|report| report.repo.as_str())
            .collect(),
    ));
    for report in with_status(Status::Failed) {
        let mut line = format!("failed: {}", report.repo);
        if let Some(details) = report.details() {
            line.push_str(&format!(" ({details})"));
        }
        if with_errors && let Some(error) = &report.error {
            line.push_str(&format!(": {error}"));
        }
        lines.push(line);
    }
    lines
}

/// A run that did not reach every repository; `reports` holds the ones it finished.
fn report_interrupted(
    as_json: bool,
    reason: &shutdown::Interrupted,
    reports: &[RepoReport],
    total: usize,
) -> Result<u8> {
    let error = format!(
        "{reason}: {} of {total} repositories not backed up",
        total - reports.len()
    );
    log::info(format_args!("Error: {error}"));
    print(&if as_json {
        let report = json!({
            "status": "interrupted", "exit_code": FATAL, "error": error, "repos": reports
        });
        format!("{report:#}")
    } else {
        format!("{}\n{error}", run_summary(reports))
    })?;
    Ok(FATAL)
}

fn verify_summary(reports: &[CheckReport], failed: usize) -> String {
    let mut text = format!("{} items checked, {failed} failed", reports.len());
    for report in reports.iter().filter(|report| !report.ok) {
        text.push_str(&format!("\nfailed: {}", report.item));
    }
    text
}

fn finish(
    as_json: bool,
    failed: usize,
    field: &str,
    reports: Value,
    summary: impl FnOnce() -> String,
) -> Result<u8> {
    let (status, code) = if failed == 0 {
        ("success", SUCCESS)
    } else {
        ("partial_failure", PARTIAL_FAILURE)
    };
    print(&if as_json {
        let report = json!({ "status": status, "exit_code": code, field: reports });
        format!("{report:#}")
    } else {
        summary()
    })?;
    Ok(code)
}

fn print(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", log::redact(text))?;
    stdout.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_no_record_after_the_limit() {
        let run = |number| {
            Ok(Run {
                run: number,
                started_ms: 0,
                complete: true,
                selected: 0,
                counts: Counts::default(),
                repos: Vec::new(),
            })
        };
        let records = [run(2), run(1)]
            .into_iter()
            .chain(std::iter::from_fn(|| panic!("read past the limit")));

        let (runs, unreadable) = select_runs(records, &[], 2);

        assert_eq!(runs.iter().map(|run| run.run).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(unreadable, 0);
    }
}
