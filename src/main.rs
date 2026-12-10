//! Command-line interface for `agm`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agm_core::root::is_rfc3339_utc;
use agm_core::store::Hash;
use agm_import::ImportStore;
use agm_import::import::STATE_DIR;
use agm_sign::{SigningKey, TrustStore, TrustedKey};
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;

mod import;

/// The offline store directory when `--store` is not given.
const DEFAULT_STORE: &str = "./agm-store";

/// The trust store document below the offline store directory.
const TRUST_FILE: &str = "trust.json";

/// The manifest of a volume: the file `volume.json.sig` signs (protocol §9.1).
const VOLUME_FILE: &str = "volume.json";

/// The detached signature of [`VOLUME_FILE`], beside it on the medium.
const SIGNATURE_FILE: &str = "volume.json.sig";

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
    Sign {
        /// Volume directory that holds volume.json.
        #[arg(value_name = "VOLUME-DIR")]
        volume: PathBuf,
        /// Armored secret key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Signing time, RFC 3339 UTC.
        #[arg(long, value_name = "TIME")]
        at: String,
    },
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
        repository: String,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Remove a repository subscription.
    Unsubscribe {
        /// Repository to unsubscribe.
        #[arg(value_name = "REPOSITORY")]
        repository: String,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Verify and import a volume from a transfer medium.
    Import {
        /// Volume directory that holds volume.json.
        #[arg(value_name = "VOLUME-DIR")]
        volume: PathBuf,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// Do not re-read what was staged.
        #[arg(long)]
        no_verify: bool,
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
    Holes {
        /// Repository to list holes for.
        #[arg(value_name = "REPOSITORY")]
        repository: Option<String>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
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
        path: PathBuf,
        /// Local label for the signer, for example the site that holds the key.
        #[arg(long, value_name = "LABEL")]
        label: String,
        /// Time of the addition, RFC 3339 UTC.
        #[arg(long, value_name = "TIME")]
        at: String,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// List trust anchors and policies.
    List {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Revoke a trust anchor or statement.
    Revoke {
        /// Fingerprint of the trust anchor to revoke.
        #[arg(value_name = "FINGERPRINT")]
        fingerprint: String,
        /// Time of the revocation, RFC 3339 UTC.
        #[arg(long, value_name = "TIME")]
        at: String,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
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
        OnlineSubcommands::Sign { volume, key, at } => run_sign(volume, key, at),
    }
}

fn run_offline(commands: &OfflineSubcommands) -> ExitCode {
    match commands {
        OfflineSubcommands::Init => todo_command("init"),
        OfflineSubcommands::Trust(trust) => run_trust(trust),
        OfflineSubcommands::Subscribe { repository, store } => run_subscribe(repository, store),
        OfflineSubcommands::Unsubscribe { repository, store } => run_unsubscribe(repository, store),
        OfflineSubcommands::Import {
            volume,
            store,
            no_verify,
        } => run_import(volume, store, !no_verify),
        OfflineSubcommands::Status { repository, store } => {
            run_status(repository.as_deref(), store)
        }
        OfflineSubcommands::Holes { repository, store } => run_holes(repository.as_deref(), store),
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
        TrustCommands::Add {
            path,
            label,
            at,
            store,
        } => run_trust_add(path, label, at, store),
        TrustCommands::List { store } => run_trust_list(store),
        TrustCommands::Revoke {
            fingerprint,
            at,
            store,
        } => run_trust_revoke(fingerprint, at, store),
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

/// Import the volume in `volume_dir` and print one line per transition,
/// then the summary line (protocol §6).
fn run_import(volume_dir: &Path, store_dir: &Path, verify: bool) -> ExitCode {
    let report = match import::run(volume_dir, store_dir, verify) {
        Ok(report) => report,
        Err(message) => return fail(&message),
    };
    for line in &report.lines {
        if !write_stdout(line) {
            return ExitCode::FAILURE;
        }
    }
    for note in &report.notes {
        write_stderr(note);
    }
    if !write_stdout(&report.summary()) {
        return ExitCode::FAILURE;
    }
    if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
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

/// Print one line per hole in `repository`, or in every repository of the
/// store.
fn run_holes(repository: Option<&str>, store_dir: &Path) -> ExitCode {
    let store = match ImportStore::open(store_dir) {
        Ok(store) => store,
        Err(error) => return fail(&error),
    };
    match hole_lines(&store, repository) {
        Ok(lines) => print_lines(&lines),
        Err(message) => fail(&message),
    }
}

/// The hole lines of `repository`, or of every repository of the store:
/// one line per hash in the missing set, sorted, repositories in id order.
///
/// Returns the message for stderr when a state cannot be read or
/// `repository` has none.
fn hole_lines(store: &ImportStore, repository: Option<&str>) -> Result<Vec<String>, String> {
    let repositories = match repository {
        Some(repository) => vec![repository.to_string()],
        None => store.repositories().map_err(|error| error.to_string())?,
    };
    let mut lines = Vec::new();
    for repository in &repositories {
        let Some(state) = store.state(repository).map_err(|error| error.to_string())? else {
            return Err(format!("the store has no state for {repository:?}"));
        };
        let mut missing = state.missing;
        missing.sort_unstable();
        lines.extend(missing.into_iter().map(|hash| hash.to_hex()));
    }
    Ok(lines)
}

/// Add the certificate at `path` to the trust store and print its
/// fingerprint, for the operator to confirm out of band (protocol §9.4).
fn run_trust_add(path: &Path, label: &str, at: &str, store_dir: &Path) -> ExitCode {
    let certificate = match fs::read_to_string(path) {
        Ok(certificate) => certificate,
        Err(error) => return fail(&format!("reading {}: {error}", path.display())),
    };
    // Parsing the certificate here is what verifies it: a file that is not
    // an armored v6 certificate whose self-signatures verify is refused.
    let key = match TrustedKey::from_certificate(&certificate, label, at) {
        Ok(key) => key,
        Err(error) => return fail(&error),
    };
    let mut trust = match read_trust(store_dir) {
        Ok(trust) => trust,
        Err(message) => return fail(&message),
    };
    let fingerprint = key.fingerprint.clone();
    if let Err(error) = trust.add(key) {
        return fail(&error);
    }
    if let Err(message) = save_trust(store_dir, &trust) {
        return fail(&message);
    }
    finish(write_stdout(&fingerprint))
}

/// Print every signer of the trust store.
fn run_trust_list(store_dir: &Path) -> ExitCode {
    let trust = match read_trust(store_dir) {
        Ok(trust) => trust,
        Err(message) => return fail(&message),
    };
    print_lines(&trust_lines(&trust))
}

/// Revoke a signer of the trust store and print its fingerprint.
fn run_trust_revoke(fingerprint: &str, at: &str, store_dir: &Path) -> ExitCode {
    let mut trust = match read_trust(store_dir) {
        Ok(trust) => trust,
        Err(message) => return fail(&message),
    };
    if let Err(error) = trust.revoke(fingerprint, at) {
        return fail(&error);
    }
    if let Err(message) = save_trust(store_dir, &trust) {
        return fail(&message);
    }
    finish(write_stdout(fingerprint))
}

/// The trust store as one line per signer, sorted by fingerprint:
/// `<fingerprint> <label> revoked|ok`.
fn trust_lines(trust: &TrustStore) -> Vec<String> {
    let mut lines = Vec::new();
    for fingerprint in trust.fingerprints() {
        let Some(entry) = trust.get(fingerprint) else {
            continue;
        };
        let state = if entry.revoked_at.is_some() {
            "revoked"
        } else {
            "ok"
        };
        lines.push(format!("{fingerprint} {} {state}", entry.label));
    }
    lines
}

/// Read the trust store document below `store_dir`; a missing file is an
/// empty store, so a site that has not bootstrapped yet lists nothing.
///
/// Returns the message for stderr when the document cannot be read or does
/// not parse.
fn read_trust(store_dir: &Path) -> Result<TrustStore, String> {
    let path = store_dir.join(TRUST_FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(TrustStore::new()),
        Err(error) => return Err(format!("reading {}: {error}", path.display())),
    };
    TrustStore::from_cjson(&text).map_err(|error| error.to_string())
}

/// Write the trust store document below `store_dir`, creating the store
/// directory, through a temporary file and a rename.
fn save_trust(store_dir: &Path, trust: &TrustStore) -> Result<(), String> {
    let path = store_dir.join(TRUST_FILE);
    let text = trust.to_cjson().map_err(|error| error.to_string())?;
    if let Err(error) = fs::create_dir_all(store_dir) {
        return Err(format!("creating {}: {error}", store_dir.display()));
    }
    write_atomic(&path, text.as_bytes())
        .map_err(|error| format!("writing {}: {error}", path.display()))
}

/// Create the empty state of `repository`.
///
/// The state document is written at sequence `0` with no root, no kept
/// roots and nothing missing: a subscription before the first transition,
/// which is what a volume with a `null` base applies to (protocol §4.1,
/// §6.3). An existing state is refused, so subscribing never resets one.
fn run_subscribe(repository: &str, store_dir: &Path) -> ExitCode {
    let store = match ImportStore::open(store_dir) {
        Ok(store) => store,
        Err(error) => return fail(&error),
    };
    match store.state(repository) {
        Ok(Some(_)) => {
            write_stderr(&format!("the store already has a state for {repository:?}"));
            ExitCode::FAILURE
        }
        // Recording an empty structural list is the state module's write of
        // a repository at nothing: it stores the empty state when the
        // repository has no document yet.
        Ok(None) => match store.set_structural_missing(repository, &[]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => fail(&error),
        },
        Err(error) => fail(&error),
    }
}

/// Delete the state document of `repository` and print it.
fn run_unsubscribe(repository: &str, store_dir: &Path) -> ExitCode {
    let path = match state_path(store_dir, repository) {
        Ok(path) => path,
        Err(error) => return fail(&error),
    };
    match fs::remove_file(&path) {
        Ok(()) => finish(write_stdout(repository)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_stderr(&format!("the store has no state for {repository:?}"));
            ExitCode::FAILURE
        }
        Err(error) => fail(&error),
    }
}

/// Sign the `volume.json` of `volume_dir` with `key` and write
/// `volume.json.sig` beside it (protocol §9.1).
fn run_sign(volume_dir: &Path, key: &Path, at: &str) -> ExitCode {
    // The signature is over the exact bytes of `volume.json`, and `rPGP`
    // stamps it with its own clock; the CLI reads none. `--at` is checked
    // here so a mistyped time fails before a signature exists.
    if !is_rfc3339_utc(at) {
        return fail(&format!("the signing time {at:?} is not RFC 3339 UTC"));
    }
    let armored = match fs::read_to_string(key) {
        Ok(armored) => armored,
        Err(error) => return fail(&format!("reading {}: {error}", key.display())),
    };
    let key = match SigningKey::from_armored(&armored) {
        Ok(key) => key,
        Err(error) => return fail(&error),
    };
    let manifest = volume_dir.join(VOLUME_FILE);
    let bytes = match fs::read(&manifest) {
        Ok(bytes) => bytes,
        Err(error) => return fail(&format!("reading {}: {error}", manifest.display())),
    };
    let signature = match key.sign_detached(&bytes) {
        Ok(signature) => signature,
        Err(error) => return fail(&error),
    };
    let path = volume_dir.join(SIGNATURE_FILE);
    if let Err(error) = write_atomic(&path, &signature) {
        return fail(&format!("writing {}: {error}", path.display()));
    }
    finish(write_stdout(&format!(
        "signed {} bytes as {}",
        signature.len(),
        key.fingerprint()
    )))
}

/// The state document of `repository` below the store directory, refusing a
/// repository id that cannot name a file safely (protocol §1).
fn state_path(store_dir: &Path, repository: &str) -> Result<PathBuf, agm_import::Error> {
    if !agm_core::root::is_repository_id(repository) {
        return Err(agm_import::Error::InvalidRepository(repository.to_string()));
    }
    Ok(store_dir.join(STATE_DIR).join(format!("{repository}.json")))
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

/// Print every line to stdout; fails on the first one that cannot be
/// written.
fn print_lines(lines: &[String]) -> ExitCode {
    for line in lines {
        if !write_stdout(line) {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Print `line` to stderr, ignoring a failure to write it.
fn write_stderr(line: &str) {
    writeln!(io::stderr(), "{line}").ok();
}

/// Write `bytes` to `path` through a temporary file and a rename, so a
/// reader sees the old file or the new one and never half of either
/// (protocol §5.5).
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let missing = |what: &str| io::Error::new(io::ErrorKind::InvalidInput, what);
    let directory = path.parent().ok_or_else(|| missing("no directory"))?;
    let name = path
        .file_name()
        .ok_or_else(|| missing("no file name to build a temporary name from"))?;
    let temporary = directory.join(format!(".tmp-{}", name.to_string_lossy()));
    let written = fs::write(&temporary, bytes).and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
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
    use std::fs;

    use super::*;

    const ADDED_AT: &str = "2026-12-10T00:00:00Z";
    const REVOKED_AT: &str = "2026-12-11T00:00:00Z";

    /// A temporary store or volume directory of the test, cleaned first.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agm-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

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
                        command: Some(OfflineSubcommands::Import {
                            volume,
                            store,
                            no_verify: false,
                        }),
                    },
                    ..
                }) if volume == std::path::Path::new("/media/x")
                    && store == std::path::Path::new(DEFAULT_STORE)
            ),
            "`agm import /media/x` should parse and default --store"
        );
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "import",
                    "/media/x",
                    "--store",
                    "/srv/agm",
                    "--no-verify",
                ]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Import {
                            volume,
                            store,
                            no_verify: true,
                        }),
                    },
                    ..
                }) if volume == std::path::Path::new("/media/x")
                    && store == std::path::Path::new("/srv/agm")
            ),
            "`agm import <volume-dir> --store <dir> --no-verify` should parse"
        );
        // The volume directory is required.
        assert!(Cli::try_parse_from(["agm", "import"]).is_err());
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
    fn parses_holes_with_and_without_repository() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "holes"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Holes {
                            repository: None,
                            store,
                        }),
                    },
                    ..
                }) if store == std::path::Path::new(DEFAULT_STORE)
            ),
            "`agm holes` should default --store to ./agm-store"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "holes", "pypi", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Holes {
                            repository: Some(repository),
                            store,
                        }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new("/srv/agm")
            ),
            "`agm holes pypi --store /srv/agm` should parse"
        );
    }

    #[test]
    fn parses_trust_list() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "trust", "list", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Trust(TrustCommands::List { store })),
                    },
                    ..
                }) if store == std::path::Path::new("/srv/agm")
            ),
            "`agm trust list --store /srv/agm` should parse"
        );
    }

    #[test]
    fn parses_trust_add_with_label_and_time() {
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "trust",
                    "add",
                    "bootstrap/signer.pgp",
                    "--label",
                    "build",
                    "--at",
                    "2026-12-10T00:00:00Z",
                    "--store",
                    "/srv/agm",
                ]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Trust(TrustCommands::Add {
                            path,
                            label,
                            at,
                            store,
                        })),
                    },
                    ..
                }) if path == std::path::Path::new("bootstrap/signer.pgp")
                    && label == "build"
                    && at == ADDED_AT
                    && store == std::path::Path::new("/srv/agm")
            ),
            "`agm trust add <path> --label <label> --at <time>` should parse"
        );
        // The path, the label and the time are required.
        assert!(Cli::try_parse_from(["agm", "trust", "add"]).is_err());
        assert!(
            Cli::try_parse_from(["agm", "trust", "add", "signer.pgp", "--at", ADDED_AT]).is_err()
        );
        assert!(
            Cli::try_parse_from(["agm", "trust", "add", "signer.pgp", "--label", "build"]).is_err()
        );
    }

    #[test]
    fn parses_trust_revoke_with_fingerprint_and_time() {
        let fingerprint = "ab".repeat(32);
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "trust",
                    "revoke",
                    fingerprint.as_str(),
                    "--at",
                    REVOKED_AT,
                    "--store",
                    "/srv/agm",
                ]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Trust(TrustCommands::Revoke {
                            fingerprint,
                            at,
                            store,
                        })),
                    },
                    ..
                }) if fingerprint == "ab".repeat(32)
                    && at == REVOKED_AT
                    && store == std::path::Path::new("/srv/agm")
            ),
            "`agm trust revoke <fingerprint> --at <time>` should parse"
        );
        // The fingerprint and the time are required.
        assert!(Cli::try_parse_from(["agm", "trust", "revoke"]).is_err());
        assert!(Cli::try_parse_from(["agm", "trust", "revoke", fingerprint.as_str()]).is_err());
    }

    #[test]
    fn parses_subscribe_with_optional_store() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "subscribe", "pypi"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Subscribe { repository, store }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new(DEFAULT_STORE)
            ),
            "`agm subscribe pypi` should parse and default --store"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "subscribe", "pypi", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Subscribe { repository, store }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new("/srv/agm")
            ),
            "`agm subscribe pypi --store /srv/agm` should parse"
        );
        // The repository is required.
        assert!(Cli::try_parse_from(["agm", "subscribe"]).is_err());
    }

    #[test]
    fn parses_unsubscribe_with_optional_store() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "unsubscribe", "pypi"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Unsubscribe { repository, store }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new(DEFAULT_STORE)
            ),
            "`agm unsubscribe pypi` should parse and default --store"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "unsubscribe", "pypi", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Unsubscribe { repository, store }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new("/srv/agm")
            ),
            "`agm unsubscribe pypi --store /srv/agm` should parse"
        );
        assert!(Cli::try_parse_from(["agm", "unsubscribe"]).is_err());
    }

    #[test]
    fn parses_sign_with_volume_key_and_time() {
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm",
                    "sign",
                    "/media/agm-bundle-v1",
                    "--key",
                    "signer.pgp",
                    "--at",
                    ADDED_AT,
                ]),
                Ok(Cli {
                    online: OnlineCommands {
                        command: Some(OnlineSubcommands::Sign { volume, key, at }),
                    },
                    ..
                }) if volume == std::path::Path::new("/media/agm-bundle-v1")
                    && key == std::path::Path::new("signer.pgp")
                    && at == ADDED_AT
            ),
            "`agm sign <volume-dir> --key <path> --at <time>` should parse"
        );
        // All three arguments are required.
        assert!(
            Cli::try_parse_from(["agm", "sign", "/media/agm-bundle-v1", "--at", ADDED_AT]).is_err()
        );
        assert!(
            Cli::try_parse_from(["agm", "sign", "/media/agm-bundle-v1", "--key", "k.pgp"]).is_err()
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

    #[test]
    fn holes_lists_the_missing_set_of_a_repository() {
        let root = temp_dir("holes");
        assert_eq!(run_subscribe("pypi", &root), ExitCode::SUCCESS);
        {
            let store = ImportStore::open(&root).expect("open the store");
            assert_eq!(
                hole_lines(&store, None).expect("no holes"),
                Vec::<String>::new()
            );
        }

        // A state with holes lists them sorted.
        let first = Hash::from_bytes([0x22; 32]);
        let second = Hash::from_bytes([0x11; 32]);
        let state = agm_import::RepoState {
            repository: "pypi".to_string(),
            seq: 0,
            root: None,
            keep: Vec::new(),
            live: None,
            missing: vec![first, second],
        };
        fs::write(
            root.join(STATE_DIR).join("pypi.json"),
            state.to_cjson().expect("render the state"),
        )
        .expect("write the state");
        let expected = vec![second.to_hex(), first.to_hex()];
        {
            let store = ImportStore::open(&root).expect("reopen the store");
            assert_eq!(hole_lines(&store, None).expect("holes"), expected);
            assert_eq!(hole_lines(&store, Some("pypi")).expect("holes"), expected);
            // A named repository without a state is an error.
            assert!(hole_lines(&store, Some("cargo")).is_err());
        }

        assert_eq!(run_holes(None, &root), ExitCode::SUCCESS);
        assert_eq!(run_holes(Some("pypi"), &root), ExitCode::SUCCESS);
        assert_eq!(run_holes(Some("cargo"), &root), ExitCode::FAILURE);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn subscribe_writes_an_empty_state_and_unsubscribe_removes_it() {
        let root = temp_dir("subscribe");
        assert_eq!(run_subscribe("pypi", &root), ExitCode::SUCCESS);
        {
            let store = ImportStore::open(&root).expect("open the store");
            assert_eq!(
                store.state("pypi").expect("read the state"),
                Some(agm_import::RepoState::at_nothing("pypi"))
            );
        }

        // An existing state and an invalid repository id are refused.
        assert_eq!(run_subscribe("pypi", &root), ExitCode::FAILURE);
        assert_eq!(run_subscribe("../escape", &root), ExitCode::FAILURE);
        assert_eq!(run_unsubscribe("../escape", &root), ExitCode::FAILURE);

        assert_eq!(run_unsubscribe("pypi", &root), ExitCode::SUCCESS);
        {
            let store = ImportStore::open(&root).expect("reopen the store");
            assert!(store.state("pypi").expect("read the state").is_none());
        }
        // Unsubscribing twice is refused: the state is gone.
        assert_eq!(run_unsubscribe("pypi", &root), ExitCode::FAILURE);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trust_add_list_and_revoke_roundtrip() {
        let root = temp_dir("trust");
        fs::create_dir_all(&root).expect("create the store directory");
        let key = SigningKey::generate("AGM Test <sign@example.com>").expect("generate a key");
        let certificate_path = root.join("signer.pgp");
        fs::write(
            &certificate_path,
            key.certificate_armored().expect("armor the certificate"),
        )
        .expect("write the certificate");

        // A store without a document lists nothing.
        assert_eq!(run_trust_list(&root), ExitCode::SUCCESS);
        assert_eq!(
            trust_lines(&read_trust(&root).expect("empty store")),
            Vec::<String>::new()
        );

        assert_eq!(
            run_trust_add(&certificate_path, "bootstrap", ADDED_AT, &root),
            ExitCode::SUCCESS
        );
        let trust = read_trust(&root).expect("read the trust store");
        let fingerprint = key.fingerprint();
        assert_eq!(trust.fingerprints(), vec![fingerprint.as_str()]);
        let entry = trust.get(&fingerprint).expect("the added key");
        assert_eq!(entry.label, "bootstrap");
        assert_eq!(entry.added_at, ADDED_AT);
        assert_eq!(entry.revoked_at, None);
        assert_eq!(
            trust_lines(&trust),
            vec![format!("{fingerprint} bootstrap ok")]
        );

        // The same key again and a file that is not a certificate are
        // refused, and both leave the document alone.
        assert_eq!(
            run_trust_add(&certificate_path, "again", ADDED_AT, &root),
            ExitCode::FAILURE
        );
        let broken = root.join("broken.pgp");
        fs::write(&broken, "not an armored certificate").expect("write the file");
        assert_eq!(
            run_trust_add(&broken, "bootstrap", ADDED_AT, &root),
            ExitCode::FAILURE
        );
        assert_eq!(read_trust(&root).expect("reread"), trust);

        // Revocation keeps the entry and marks it.
        assert_eq!(
            run_trust_revoke(&fingerprint, REVOKED_AT, &root),
            ExitCode::SUCCESS
        );
        let trust = read_trust(&root).expect("reread the trust store");
        assert_eq!(
            trust
                .get(&fingerprint)
                .expect("the revoked key")
                .revoked_at
                .as_deref(),
            Some(REVOKED_AT)
        );
        assert_eq!(
            trust_lines(&trust),
            vec![format!("{fingerprint} bootstrap revoked")]
        );
        // A second revocation and an unknown fingerprint are refused.
        assert_eq!(
            run_trust_revoke(&fingerprint, REVOKED_AT, &root),
            ExitCode::FAILURE
        );
        assert_eq!(
            run_trust_revoke(&"0".repeat(64), REVOKED_AT, &root),
            ExitCode::FAILURE
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trust_list_rejects_a_document_that_does_not_parse() {
        let root = temp_dir("trust-broken");
        fs::create_dir_all(&root).expect("create the store directory");
        fs::write(root.join(TRUST_FILE), r#"{"agm":"trust/1"}"#).expect("write the document");
        assert!(read_trust(&root).is_err());
        assert_eq!(run_trust_list(&root), ExitCode::FAILURE);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sign_writes_a_detached_signature_beside_volume_json() {
        let root = temp_dir("sign");
        let volume = root.join("agm-20261210T0000Z-00000000-v1");
        fs::create_dir_all(&volume).expect("create the volume directory");
        let manifest = br#"{"agm":"volume/1","bundle":"20261210T0000Z-00000000","created":"2026-12-10T00:00:00Z"}"#;
        fs::write(volume.join(VOLUME_FILE), manifest).expect("write volume.json");
        let key = SigningKey::generate("AGM Test <sign@example.com>").expect("generate a key");
        let key_path = root.join("signer.pgp");
        fs::write(&key_path, key.to_armored().expect("armor the secret key"))
            .expect("write the key");

        assert_eq!(run_sign(&volume, &key_path, ADDED_AT), ExitCode::SUCCESS);
        let signature = fs::read(volume.join(SIGNATURE_FILE)).expect("read the signature");
        let verification = agm_sign::verify_detached(
            &signature,
            manifest,
            &key.certificate_armored().expect("armor the certificate"),
            &agm_sign::REQUIRED_ALGORITHMS,
        )
        .expect("verify the signature");
        assert_eq!(verification.fingerprint, key.fingerprint());
        // The signature was published by a rename, not written in place.
        let temporary = volume.join(format!(".tmp-{SIGNATURE_FILE}"));
        assert!(
            !temporary.exists(),
            "{} was left behind",
            temporary.display()
        );

        // A volume that is not there and a time that is not RFC 3339 UTC are
        // refused.
        assert_eq!(
            run_sign(&root.join("absent"), &key_path, ADDED_AT),
            ExitCode::FAILURE
        );
        assert_eq!(run_sign(&volume, &key_path, "tomorrow"), ExitCode::FAILURE);
        let _ = fs::remove_dir_all(&root);
    }
}
