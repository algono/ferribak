use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "Exit codes: 0 success, 1 some repositories failed, 2 fatal/config/auth/lock error or interrupted.\n\
                  Tokens are read from FERRIBAK_GITHUB_TOKEN, GH_TOKEN, GITHUB_TOKEN or github.token_file, plus every file in github.token_files."
)]
pub struct Cli {
    /// Configuration file (default: the path printed by `ferribak config`)
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Write diagnostics to stderr
    #[arg(long, global = true)]
    pub debug: bool,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Mark the configured destination directory as a backup destination
    Init,
    /// Back up the selected repositories
    Run(Selection),
    /// List the repositories `run` would back up, without touching the destination
    List(Output),
    /// Re-check every stored mirror and bundle (offline)
    Verify(Output),
    /// Show what past runs changed, newest first (offline)
    History(History),
    /// Print the resolved configuration path
    Config,
}

#[derive(Args)]
pub struct Selection {
    /// Only back up this selected repository (repeatable)
    #[arg(long = "repo", value_name = "OWNER/NAME")]
    pub repos: Vec<String>,
    #[command(flatten)]
    pub output: Output,
}

#[derive(Args)]
pub struct History {
    /// Only show this repository (repeatable)
    #[arg(long = "repo", value_name = "OWNER/NAME")]
    pub repos: Vec<String>,
    /// Number of runs to show; 0 shows all that are kept
    #[arg(long, value_name = "N", default_value_t = 10)]
    pub limit: usize,
    #[command(flatten)]
    pub output: Output,
}

#[derive(Args)]
pub struct Output {
    /// Write a JSON report to stdout
    #[arg(long)]
    pub json: bool,
}

impl Commands {
    pub fn json(&self) -> bool {
        match self {
            Self::Run(args) => args.output.json,
            Self::History(args) => args.output.json,
            Self::List(args) | Self::Verify(args) => args.json,
            Self::Init | Self::Config => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_consistent_and_has_no_token_flag() {
        Cli::command().debug_assert();
        assert!(Cli::try_parse_from(["ferribak", "run", "--token", "x"]).is_err());
    }
}
