//! Command-line interface for `agm`.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agm_core::store::Hash;
use agm_import::ImportStore;
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;

/// The offline store directory when `--store` is not given.
const DEFAULT_STORE: &str = "./agm-store";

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
    Status {
        /// Repository to show.
        #[arg(value_name = "REPOSITORY")]
        repository: Option<String>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// List holes in the offline store.
    Holes,
    /// Activate a snapshot for a repository.
    Activate {
        /// Repository to activate.
        #[arg(value_name = "REPOSITORY")]
        repository: String,
        /// Root to activate.
        #[arg(value_name = "ROOT")]
        root: String,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Garbage-collect the offline store.
    Gc {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Check the offline store invariant.
    Verify {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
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
        OfflineSubcommands::Status { repository, store } => {
            run_status(repository.as_deref(), store)
        }
        OfflineSubcommands::Holes => todo_command("holes"),
        OfflineSubcommands::Activate {
            repository,
            root,
            store,
        } => run_activate(repository, root, store),
        OfflineSubcommands::Gc { store } => run_gc(store),
        OfflineSubcommands::Verify { store } => run_verify(store),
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

/// Print `ok: <n> repositories, <m> roots, <k> blobs`, or every problem
/// found, one per line on stderr.
fn run_verify(store_dir: &Path) -> ExitCode {
    let store = match ImportStore::open(store_dir) {
        Ok(store) => store,
        Err(error) => return fail(&error),
    };
    let report = match store.verify() {
        Ok(report) => report,
        Err(error) => return fail(&error),
    };
    if report.ok() {
        return finish(write_stdout(&format!(
            "ok: {} repositories, {} roots, {} blobs",
            report.repositories, report.roots, report.blobs
        )));
    }
    for problem in &report.problems {
        write_stderr(problem);
    }
    ExitCode::FAILURE
}

/// Print what garbage collection kept and removed, and fail when the store
/// is damaged and the sweep was skipped.
fn run_gc(store_dir: &Path) -> ExitCode {
    let store = match ImportStore::open(store_dir) {
        Ok(store) => store,
        Err(error) => return fail(&error),
    };
    let report = match store.gc() {
        Ok(report) => report,
        Err(error) => return fail(&error),
    };
    if !write_stdout(&format!(
        "kept {}, removed {} blobs ({} bytes)",
        report.kept, report.removed, report.bytes_freed
    )) {
        return ExitCode::FAILURE;
    }
    if report.damaged {
        write_stderr("warning: the store is damaged, nothing was removed");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Print one line per repository, or only `repository` when it is given.
fn run_status(repository: Option<&str>, store_dir: &Path) -> ExitCode {
    let store = match ImportStore::open(store_dir) {
        Ok(store) => store,
        Err(error) => return fail(&error),
    };
    let repositories = match store.repositories() {
        Ok(repositories) => repositories,
        Err(error) => return fail(&error),
    };
    let selected = match repository {
        Some(repository) if repositories.iter().any(|entry| entry == repository) => {
            vec![repository.to_string()]
        }
        Some(repository) => {
            write_stderr(&format!("the store has no state for {repository:?}"));
            return ExitCode::FAILURE;
        }
        None => repositories,
    };
    for repository in &selected {
        let state = match store.state(repository) {
            Ok(Some(state)) => state,
            Ok(None) => continue,
            Err(error) => return fail(&error),
        };
        if !write_stdout(&format!(
            "{} seq={} root={} live={} missing={}",
            state.repository,
            state.seq,
            hex_or_none(state.root),
            hex_or_none(state.live),
            state.missing.len()
        )) {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Make `root` live for `repository` and print it.
fn run_activate(repository: &str, root: &str, store_dir: &Path) -> ExitCode {
    let root = match Hash::from_hex(root) {
        Ok(hash) => hash,
        Err(error) => return fail(&error),
    };
    let store = match ImportStore::open(store_dir) {
        Ok(store) => store,
        Err(error) => return fail(&error),
    };
    if let Err(error) = store.activate(repository, &root) {
        return fail(&error);
    }
    finish(write_stdout(&root.to_hex()))
}

/// `hash` in lowercase hex, or `none`.
fn hex_or_none(hash: Option<Hash>) -> String {
    match hash {
        Some(hash) => hash.to_hex(),
        None => "none".to_string(),
    }
}

/// Print `line` to stdout; `false` when it cannot be written.
fn write_stdout(line: &str) -> bool {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{line}").is_ok()
}

/// Print `line` to stderr, ignoring a failure to write it.
fn write_stderr(line: &str) {
    writeln!(io::stderr(), "{line}").ok();
}

/// Report `error` on stderr and fail.
fn fail(error: &impl std::fmt::Display) -> ExitCode {
    write_stderr(&error.to_string());
    ExitCode::FAILURE
}

/// The exit code for a command whose output was written.
fn finish(written: bool) -> ExitCode {
    if written {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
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
    fn parses_verify_with_store() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "verify", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Verify { store }),
                    },
                    ..
                }) if store == std::path::Path::new("/srv/agm")
            ),
            "`agm verify --store /srv/agm` should parse"
        );
        // The default store is `./agm-store`.
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "verify"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Verify { store }),
                    },
                    ..
                }) if store == std::path::Path::new(DEFAULT_STORE)
            ),
            "`agm verify` should default --store to ./agm-store"
        );
    }

    #[test]
    fn parses_gc_with_store() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "gc", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Gc { store }),
                    },
                    ..
                }) if store == std::path::Path::new("/srv/agm")
            ),
            "`agm gc --store /srv/agm` should parse"
        );
    }

    #[test]
    fn parses_status_with_optional_repository_and_store() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "status", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status {
                            repository: None,
                            store,
                        }),
                    },
                    ..
                }) if store == std::path::Path::new("/srv/agm")
            ),
            "`agm status --store /srv/agm` should parse"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "status", "pypi", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status {
                            repository: Some(repository),
                            store,
                        }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new("/srv/agm")
            ),
            "`agm status pypi --store /srv/agm` should parse"
        );
    }

    #[test]
    fn parses_activate_with_repository_and_root() {
        let hex = "11".repeat(32);
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "activate",
                    "pypi",
                    hex.as_str(),
                    "--store",
                    "/srv/agm",
                ]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Activate {
                            repository,
                            root,
                            store,
                        }),
                    },
                    ..
                }) if repository == "pypi"
                    && root == hex.as_str()
                    && store == std::path::Path::new("/srv/agm")
            ),
            "`agm activate <repository> <root> --store <dir>` should parse"
        );
        // Both positionals are required.
        assert!(Cli::try_parse_from(["agm", "activate", "pypi"]).is_err());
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
