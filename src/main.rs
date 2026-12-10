//! Command-line interface for `agm`.

use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;

// Each group is an `Args` wrapper; flattening it into `Cli` merges its
// subcommands into the top-level command tree.
/// Mirror repositories, toolchains and git for air-gapped networks.
#[derive(Parser)]
#[command(name = "agm", version, about, long_about = None)]
struct Cli {
    #[command(flatten)]
    online: OnlineCommands,
    #[command(flatten)]
    offline: OfflineCommands,
    #[command(flatten)]
    both: BothCommands,
}

/// Online-side commands.
#[derive(Args)]
#[command(about = "Online commands")]
struct OnlineCommands {
    #[command(subcommand)]
    command: Option<OnlineSubcommands>,
}

/// Online subcommands.
#[derive(Subcommand)]
enum OnlineSubcommands {
    /// Fetch upstream sources into the online store.
    Sync,
    /// Select a snapshot and write a plan.
    Plan {
        /// Reference time.
        #[arg(long)]
        reference_time: Option<String>,
    },
    /// Export a channel release or seed to a transfer medium.
    Export {
        /// Channel to export, for example weekly.
        #[arg(long, conflicts_with = "seed")]
        channel: Option<String>,
        /// Export a seed instead of a channel release.
        #[arg(long, conflicts_with = "channel")]
        seed: bool,
        /// Destination medium or directory.
        #[arg(long)]
        to: Option<String>,
    },
    /// Sign an exported volume.
    Sign,
}

/// Offline-side commands.
#[derive(Args)]
#[command(about = "Offline commands")]
struct OfflineCommands {
    #[command(subcommand)]
    command: Option<OfflineSubcommands>,
}

/// Offline subcommands.
#[derive(Subcommand)]
enum OfflineSubcommands {
    /// Create a new offline store.
    Init,
    /// Manage trust anchors and policies.
    #[command(subcommand)]
    Trust(TrustCommands),
    /// Subscribe the offline store to a repository.
    Subscribe {
        /// Repository to subscribe.
        #[arg(value_name = "REPOSITORY")]
        repository: Option<String>,
    },
    /// Remove a repository subscription.
    Unsubscribe {
        /// Repository to unsubscribe.
        #[arg(value_name = "REPOSITORY")]
        repository: Option<String>,
    },
    /// Verify and apply an import volume.
    Import {
        /// Volume to import.
        #[arg(value_name = "PATH")]
        path: Option<String>,
    },
    /// Show the offline store state.
    Status,
    /// List holes in the offline store.
    Holes,
    /// Activate a snapshot for a repository.
    Activate {
        /// Repository to activate.
        #[arg(value_name = "REPOSITORY")]
        repository: Option<String>,
        /// Snapshot to activate.
        #[arg(value_name = "ID")]
        id: Option<String>,
    },
    /// Garbage-collect the offline store.
    Gc,
    /// Check the offline store invariant.
    Verify,
    /// Make a consistent copy of the offline store.
    Backup,
    /// Serve the offline store over HTTPS.
    Serve,
}

/// Trust subcommands.
#[derive(Subcommand)]
enum TrustCommands {
    /// Add a trust anchor or statement.
    Add {
        /// Path to the certificate or trust statement to add.
        #[arg(value_name = "PATH")]
        path: Option<String>,
    },
    /// List trust anchors and policies.
    List,
    /// Revoke a trust anchor or statement.
    Revoke {
        /// Identifier of the trust anchor or statement to revoke.
        #[arg(value_name = "ID")]
        id: Option<String>,
    },
}

/// Commands available on both sides.
#[derive(Args)]
#[command(about = "Commands available on both sides")]
struct BothCommands {
    #[command(subcommand)]
    command: Option<BothSubcommands>,
}

/// Commands available on both sides.
#[derive(Subcommand)]
enum BothSubcommands {
    /// Copy a volume to another medium.
    Copy,
    /// Print shell completions for agm.
    Completions {
        /// Shell to generate completions for.
        #[arg(value_name = "SHELL")]
        shell: Option<Shell>,
    },
}

fn main() -> ExitCode {
    match Cli::try_parse() {
        Ok(cli) => run(&cli),
        Err(err) => {
            if err.print().is_err() {
                writeln!(io::stderr(), "failed to write help or error output").ok();
            }
            match u8::try_from(err.exit_code()) {
                Ok(code) => ExitCode::from(code),
                Err(_) => ExitCode::FAILURE,
            }
        }
    }
}

fn run(cli: &Cli) -> ExitCode {
    if let Some(online) = &cli.online.command {
        return run_online(online);
    }
    if let Some(offline) = &cli.offline.command {
        return run_offline(offline);
    }
    if let Some(both) = &cli.both.command {
        return run_both(both);
    }
    todo_command("agm")
}

fn run_online(commands: &OnlineSubcommands) -> ExitCode {
    match commands {
        OnlineSubcommands::Sync => todo_command("sync"),
        OnlineSubcommands::Plan { .. } => todo_command("plan"),
        OnlineSubcommands::Export { .. } => todo_command("export"),
        OnlineSubcommands::Sign => todo_command("sign"),
    }
}

fn run_offline(commands: &OfflineSubcommands) -> ExitCode {
    match commands {
        OfflineSubcommands::Init => todo_command("init"),
        OfflineSubcommands::Trust(trust) => run_trust(trust),
        OfflineSubcommands::Subscribe { .. } => todo_command("subscribe"),
        OfflineSubcommands::Unsubscribe { .. } => todo_command("unsubscribe"),
        OfflineSubcommands::Import { .. } => todo_command("import"),
        OfflineSubcommands::Status => todo_command("status"),
        OfflineSubcommands::Holes => todo_command("holes"),
        OfflineSubcommands::Activate { .. } => todo_command("activate"),
        OfflineSubcommands::Gc => todo_command("gc"),
        OfflineSubcommands::Verify => todo_command("verify"),
        OfflineSubcommands::Backup => todo_command("backup"),
        OfflineSubcommands::Serve => todo_command("serve"),
    }
}

fn run_trust(commands: &TrustCommands) -> ExitCode {
    match commands {
        TrustCommands::Add { .. } => todo_command("trust add"),
        TrustCommands::List => todo_command("trust list"),
        TrustCommands::Revoke { .. } => todo_command("trust revoke"),
    }
}

fn run_both(commands: &BothSubcommands) -> ExitCode {
    match commands {
        BothSubcommands::Copy => todo_command("copy"),
        BothSubcommands::Completions { shell } => match shell {
            Some(shell) => print_completions(*shell),
            None => todo_command("completions"),
        },
    }
}

fn print_completions(shell: Shell) -> ExitCode {
    let mut command = Cli::command();
    let mut stdout = io::stdout().lock();
    clap_complete::generate(shell, &mut command, "agm", &mut stdout);
    if let Err(err) = stdout.flush() {
        writeln!(io::stderr(), "failed to flush completions: {err}").ok();
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn todo_command(name: &str) -> ExitCode {
    writeln!(io::stderr(), "not implemented yet: {name}").ok();
    ExitCode::FAILURE
}

#[allow(clippy::missing_panics_doc, reason = "tests assert, which fail loudly")]
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_completions_bash() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "completions", "bash"]),
                Ok(Cli {
                    both: BothCommands {
                        command: Some(BothSubcommands::Completions {
                            shell: Some(Shell::Bash),
                        }),
                    },
                    ..
                })
            ),
            "`agm completions bash` should parse"
        );
    }

    #[test]
    fn parses_plan_with_reference_time() {
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "plan",
                    "--reference-time",
                    "2026-12-08T19:47:50Z",
                ]),
                Ok(Cli {
                    online: OnlineCommands {
                        command: Some(OnlineSubcommands::Plan {
                            reference_time: Some(reference_time),
                        }),
                    },
                    ..
                }) if reference_time == "2026-12-08T19:47:50Z"
            ),
            "`agm plan --reference-time ...` should parse"
        );
    }

    #[test]
    fn parses_export_with_channel_and_destination() {
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "export",
                    "--channel",
                    "weekly",
                    "--to",
                    "/media/x",
                ]),
                Ok(Cli {
                    online: OnlineCommands {
                        command: Some(OnlineSubcommands::Export {
                            channel: Some(channel),
                            seed: false,
                            to: Some(to),
                        }),
                    },
                    ..
                }) if channel == "weekly" && to == "/media/x"
            ),
            "`agm export --channel weekly --to /media/x` should parse"
        );
    }

    #[test]
    fn parses_import_path() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "import", "/media/x"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Import { path: Some(path) }),
                    },
                    ..
                }) if path == "/media/x"
            ),
            "`agm import /media/x` should parse"
        );
    }

    #[test]
    fn rejects_unknown_subcommand() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "bogus"]),
                Err(err) if matches!(
                    err.kind(),
                    clap::error::ErrorKind::InvalidSubcommand
                        | clap::error::ErrorKind::UnknownArgument
                )
            ),
            "an unknown subcommand should be rejected"
        );
    }

    #[test]
    fn generates_bash_completions() {
        let mut command = Cli::command();
        let mut output = Vec::new();
        clap_complete::generate(Shell::Bash, &mut command, "agm", &mut output);
        assert!(!output.is_empty(), "bash completions should not be empty");
        assert!(
            output.len() > 100,
            "bash completions should contain the command tree"
        );
    }
}
