mod cli;
mod config;
mod destination;
mod engine;
mod git;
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
            let reports = Engine {
                provider: &provider,
                destination: &destination,
                backup: &config.backup,
                scratch: &destination.scratch_dir(),
            }
            .run(&repos);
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

fn run_summary(reports: &[RepoReport]) -> String {
    let snapshots = reports.iter().filter(|r| r.snapshot.is_some()).count();
    let rotated = reports.iter().map(|r| r.rotated).sum::<usize>();
    let mut text = format!(
        "{} repositories: {} updated, {} unchanged, {} empty, {} failed; \
         {snapshots} snapshots added, {rotated} rotated out",
        reports.len(),
        count(reports, Status::Updated),
        count(reports, Status::Unchanged),
        count(reports, Status::Empty),
        count(reports, Status::Failed),
    );
    for report in reports.iter().filter(|r| r.status == Status::Failed) {
        text.push_str(&format!("\nfailed: {}", report.repo));
    }
    text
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
