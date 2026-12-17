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

mod access_log;
mod backup;
#[cfg(test)]
mod bench;
mod bootstrap;

mod copy;
#[cfg(test)]
mod e2e;
mod holes;
mod import;
mod media_cmds;
#[cfg(test)]
mod scale;
#[cfg(test)]
mod shrunk;
mod site;
mod static_tree;
#[cfg(test)]
mod test_signing;
mod trust_chain;
mod validity;
mod watch;
mod web_config;

/// The offline store directory when `--store` is not given.
const DEFAULT_STORE: &str = "./agm-store";

/// The trust store document below the offline store directory.
const TRUST_FILE: &str = "trust.json";

/// The manifest of a volume: the file `volume.json.sig` signs (protocol §9.1).
const VOLUME_FILE: &str = "volume.json";

/// The detached signature of [`VOLUME_FILE`], beside it on the medium.
const SIGNATURE_FILE: &str = "volume.json.sig";

/// The creation time of the newest volume signature the store accepted,
/// as RFC 3339 UTC, for the age bound (protocol §9.2).
const NEWEST_SIGNATURE_FILE: &str = "newest-signature";

// Each group is an `Args` wrapper; flattening it into `Cli` merges its
// subcommands into the top-level command tree.
/// Mirror repositories, toolchains and git for air-gapped networks.
#[derive(Parser)]
#[command(name = "agm", version, about, long_about = None)]
struct Cli {
    /// The database page cache of each open store, in MiB (a site holds
    /// two: its store and staging). More speeds up imports and walks of
    /// stores larger than the cache.
    #[arg(long, global = true, value_name = "MIB", default_value_t = 64)]
    db_cache: usize,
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
    Sync {
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
        /// Extra PEM root certificates to trust, for example a proxy's.
        #[arg(long, value_name = "PATH")]
        ca_file: Option<PathBuf>,
        /// Connect to this address for every host, keeping the TLS name and
        /// Host header of the URL (for tests and unusual networks).
        #[arg(long, value_name = "ADDR")]
        connect_to: Option<std::net::SocketAddr>,
    },
    /// Build each repository's snapshot from what was fetched.
    Plan {
        /// Reference time, RFC 3339 UTC; now when absent.
        #[arg(long, value_name = "TIME")]
        reference_time: Option<String>,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
    },
    /// Export a channel release or seed to a transfer medium.
    Export {
        /// Channel to export, for example weekly.
        #[arg(long, conflicts_with = "seed", required_unless_present = "seed")]
        channel: Option<String>,
        /// Export a seed instead of a channel release.
        #[arg(long, conflicts_with = "channel")]
        seed: bool,
        /// Destination medium or directory.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Most bytes per volume, such as 4GB or 700MiB; a bigger export
        /// is split across volumes. No limit when absent.
        #[arg(long, value_name = "SIZE", value_parser = agm_online::config::parse_size)]
        volume_size: Option<u64>,
        /// The transfer medium: exfat or ntfs (sized to the free space at
        /// --to), or iso:cd, iso:dvd, iso:dvd-dl, iso:bd25, iso:bd50,
        /// iso:bd100 or iso:<size>. Volumes are checked against its rules
        /// before they are written; on ISO, files of 4 GiB or more are cut
        /// into parts.
        #[arg(long, value_name = "PROFILE", value_parser = parse_media)]
        media: Option<agm_export::media::Media>,
        /// Reference time, RFC 3339 UTC; now when absent.
        #[arg(long, value_name = "TIME")]
        reference_time: Option<String>,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
    },
    /// Write the bootstrap directory of a first medium: agm binaries, the
    /// signer's certificate, and their signed SHA256SUMS.
    Bootstrap {
        /// The medium or directory; bootstrap/ is made in it.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Armored secret key file that signs SHA256SUMS.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// A binary for an offline platform, as <arch>-<os>=<path> such as
        /// x86_64-linux=target/release/agm; repeatable. This agm when absent.
        #[arg(long = "binary", value_name = "PLATFORM=PATH")]
        binaries: Vec<String>,
    },
    /// Make and sign trust statements, which every later volume carries.
    #[command(subcommand)]
    Statement(StatementCommands),
    /// Read the online configuration, agm.toml.
    #[command(subcommand)]
    Config(ConfigCommands),
    /// Generate a v6 signing key, ML-DSA-65+Ed25519 (algorithm 30).
    Keygen {
        /// The key's user id, such as "Mirror signing <ops@example.org>".
        #[arg(long, value_name = "UID")]
        user_id: String,
        /// Where to write the armored secret key (mode 0600, never replaced).
        #[arg(long, value_name = "PATH")]
        secret: PathBuf,
        /// Where to write the armored certificate, for `agm trust add`.
        #[arg(long, value_name = "PATH")]
        certificate: PathBuf,
        /// Add an SLH-DSA-SHAKE-128s signing subkey for the hash-only hedge.
        #[arg(long)]
        hedge: bool,
    },
    /// Add a signature to signed volumes (protocol §9.1).
    Cosign {
        /// Volume directories that hold volume.json and volume.json.sig.
        #[arg(value_name = "VOLUME-DIR", required = true)]
        volumes: Vec<PathBuf>,
        /// Armored secret key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Signing time, RFC 3339 UTC.
        #[arg(long, value_name = "TIME")]
        at: String,
    },
    /// Sign exported volumes, each with the same signing time.
    Sign {
        /// Volume directories that hold volume.json, or directories that
        /// hold volumes, such as the medium of an export.
        #[arg(value_name = "VOLUME-DIR", required = true)]
        volumes: Vec<PathBuf>,
        /// Armored secret key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Signing time, RFC 3339 UTC.
        #[arg(long, value_name = "TIME")]
        at: String,
    },
}

/// Configuration subcommands (DESIGN §10).
#[derive(Subcommand)]
enum ConfigCommands {
    /// Check agm.toml and print each upstream's archives and suites, as
    /// its templates expand, and what each repository keeps of them.
    Show {
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
    },
}

/// Trust statement subcommands (protocol §9.3).
#[derive(Subcommand)]
enum StatementCommands {
    /// Append an unsigned statement at the next epoch.
    Add {
        /// Trust the signer in this certificate file.
        #[arg(long, value_name = "PATH", group = "change")]
        add: Option<PathBuf>,
        /// Revoke the signer in this certificate file.
        #[arg(long, value_name = "PATH", group = "change")]
        revoke: Option<PathBuf>,
        /// Replace the groups with this trust-groups/1 file.
        #[arg(long, value_name = "PATH", group = "change")]
        set_groups: Option<PathBuf>,
        /// Replace the policy with this trust-policy/1 file.
        #[arg(long, value_name = "PATH", group = "change")]
        set_policy: Option<PathBuf>,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
    },
    /// Sign the statement at an epoch; each signer signs once.
    Sign {
        /// The statement's epoch.
        #[arg(long)]
        epoch: u64,
        /// Armored secret key file.
        #[arg(long, value_name = "PATH")]
        key: PathBuf,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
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
    /// Create a new offline store, its trust store and its local CA.
    Init {
        /// Local label for the site; it names the CA and never leaves.
        #[arg(long, value_name = "LABEL")]
        site: String,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Manage trust anchors and policies.
    #[command(subcommand)]
    Trust(TrustCommands),
    /// Replace this agm with the binary for its platform from the live
    /// snapshot of the agm repository.
    SelfUpdate {
        /// The repository that carries agm.
        #[arg(long, value_name = "ID", default_value = bootstrap::DEFAULT_REPOSITORY)]
        repository: String,
        /// The binary's path in the snapshot, <host>/<path>, when the
        /// repository holds several for this platform.
        #[arg(long, value_name = "PATH")]
        path: Option<String>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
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
    /// Verify and import volumes from a transfer medium.
    Import {
        /// Volume directories that hold volume.json, or directories that
        /// hold volumes, such as a medium, in any order: one that waits for
        /// another applies when it arrives.
        #[arg(
            value_name = "VOLUME-DIR",
            required_unless_present_any = ["drop_pending", "watch"]
        )]
        volumes: Vec<PathBuf>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// Do not re-read what was staged.
        #[arg(long)]
        no_verify: bool,
        /// Drop every staged volume that is still waiting, and its files.
        #[arg(long, conflicts_with_all = ["volumes", "watch"])]
        drop_pending: bool,
        /// Import volumes as they land in this directory, from a one-way
        /// link: each once it has settled, again when late files arrive.
        #[arg(long, value_name = "DIR", conflicts_with = "volumes")]
        watch: Option<PathBuf>,
        /// With --watch: how long to wait for a volume's missing files
        /// before importing it with holes, such as "1 day".
        #[arg(long, value_name = "DURATION", default_value = "1 day", value_parser = parse_duration)]
        settle: jiff::SignedDuration,
        /// With --watch: the time between passes.
        #[arg(long, value_name = "DURATION", default_value = "1 minute", value_parser = parse_duration)]
        interval: jiff::SignedDuration,
        /// With --watch: one pass, then exit, for running from a timer.
        #[arg(long, requires = "watch")]
        once: bool,
        /// The digest `agm sign` printed, copied by hand: the import is
        /// refused unless volume.json matches it. One volume only.
        #[arg(long, value_name = "DIGEST")]
        expect_digest: Option<String>,
        /// How long a staged volume may wait for its base, such as
        /// "90 days" or "2 weeks".
        #[arg(long, value_name = "DURATION", default_value = "90 days", value_parser = parse_duration)]
        pending_retention: jiff::SignedDuration,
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
        /// List, for an apt repository, the packages the holes remove and
        /// every package that needs one (protocol §7.1.1).
        #[arg(long, requires = "repository")]
        affected: bool,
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
        /// Collect the online directory that holds agm.toml instead: apply
        /// the [history] retention, then remove unneeded blobs.
        #[arg(long, value_name = "DIR", conflicts_with = "store")]
        online: Option<PathBuf>,
    },
    /// Check the offline store invariant.
    Verify {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// Scrub the online directory that holds agm.toml instead: re-hash
        /// every blob and fetch damaged ones again.
        #[arg(long, value_name = "DIR", conflicts_with = "store")]
        online: Option<PathBuf>,
        /// With --online: extra PEM root certificates to trust.
        #[arg(long, value_name = "PATH", requires = "online")]
        ca_file: Option<PathBuf>,
        /// With --online: connect to this address for every host.
        #[arg(long, value_name = "ADDR", requires = "online")]
        connect_to: Option<std::net::SocketAddr>,
    },
    /// Make a consistent copy of the offline store.
    ///
    /// The source store must not be written during the copy: this command
    /// does not lock it. A redb file copied mid-transaction is still
    /// consistent because redb commits atomically.
    Backup {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// Destination directory, absent or empty.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
    },
    /// Write what `agm serve` answers as plain files, for a web server
    /// (proposal §5): a new generation in DIR, then `DIR/current` switched
    /// to it.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Static {
        #[command(subcommand)]
        command: Option<StaticCommands>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// The static tree's directory.
        #[arg(long, value_name = "DIR", required = true)]
        to: Option<PathBuf>,
        /// How the files refer to the pool: hard links (the default; one
        /// file system), or copies, cloned where the file system can.
        #[arg(long, value_enum, default_value = "hardlink")]
        link: static_tree::Link,
        /// How many generations to keep: the newest, and older ones a
        /// client may still be reading.
        #[arg(long, value_name = "N", default_value_t = 2)]
        keep: usize,
    },
    /// Record the misses of a web server's access log into the wishlist,
    /// as `agm serve` records its own (proposal §5.3): each `GET` or
    /// `HEAD` answered `404` on a mirrored host.
    Wishlist {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// The access log, in the common or combined format, optionally
        /// with `host[:port]` first (`vhost_combined`).
        #[arg(long, value_name = "FILE")]
        from_log: PathBuf,
        /// The host of lines that carry none: for a log of one host.
        #[arg(long, value_name = "NAME")]
        host: Option<String>,
    },
    /// Serve the offline store over HTTPS, and its apt repositories over
    /// plain HTTP too.
    Serve {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// Address and port to listen on.
        #[arg(long, value_name = "ADDR", default_value = "0.0.0.0:443")]
        listen: std::net::SocketAddr,
        /// Address and port for plain HTTP, which answers the apt
        /// repositories' hosts only (apt's default sources are http://).
        #[arg(long, value_name = "ADDR", default_value = "0.0.0.0:80")]
        listen_http: std::net::SocketAddr,
        /// Do not listen on plain HTTP.
        #[arg(long)]
        no_http: bool,
        /// Print the names this site serves for an existing DNS server,
        /// as hosts, dnsmasq, unbound or bind, and do not serve.
        #[arg(long, value_name = "FORMAT", requires = "address")]
        print_dns: Option<agm_serve::dns::DnsFormat>,
        /// With --print-dns: the address clients reach the mirror at.
        #[arg(long, value_name = "IP", requires = "print_dns")]
        address: Option<std::net::IpAddr>,
        /// Record what clients asked for on a mirrored host and did not
        /// find, in logs/wishlist.log (off by default).
        #[arg(long)]
        wishlist: bool,
    },
}

/// `agm static` subcommands.
#[derive(Subcommand)]
enum StaticCommands {
    /// Print a web server's configuration for the current generation of a
    /// static tree, and issue the certificates it names that are absent.
    /// Run it again after each `agm static`, then reload the web server.
    WebConfig {
        /// Write nginx's configuration, for its http block (the only one).
        #[arg(long, required = true)]
        nginx: bool,
        /// Offline store directory, whose CA issues the certificates.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// The static tree's directory.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Where each host's certificate and key are, `<host>.pem` and
        /// `<host>.key`; those absent are issued by the site CA.
        #[arg(long, value_name = "DIR")]
        certs: PathBuf,
        /// nginx's listen parameter: a port, or an address and a port.
        #[arg(long, value_name = "ADDR", default_value = "443")]
        listen: String,
        /// The same for plain HTTP, which the apt hosts answer too.
        #[arg(long, value_name = "ADDR", default_value = "80")]
        listen_http: String,
        /// Do not listen on plain HTTP.
        #[arg(long)]
        no_http: bool,
        /// The access log every server writes, with the host first, for
        /// `agm wishlist --from-log`.
        #[arg(long, value_name = "FILE")]
        access_log: Option<PathBuf>,
    },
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
        /// A signer group to put the signer in, for the policy; repeatable.
        #[arg(long = "group", value_name = "GROUP")]
        groups: Vec<String>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Apply the policy change that waits for confirmation, loosening the
    /// policy (protocol §9.3).
    AcceptPolicy {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// Install a verification policy (trust-policy/1 JSON).
    SetPolicy {
        /// The policy file.
        #[arg(value_name = "PATH")]
        path: PathBuf,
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
    /// Copy a volume to another medium and check the copy.
    Copy {
        /// Volume directory that holds volume.json.
        #[arg(value_name = "VOLUME-DIR")]
        volume: PathBuf,
        /// Destination medium or directory.
        #[arg(value_name = "MEDIUM-DIR")]
        medium: PathBuf,
    },
    /// Join the payload files an ISO export cut into parts, so a scanner
    /// sees each whole; import does not need it.
    Join {
        /// Volume directory that holds volume.json.
        #[arg(value_name = "VOLUME-DIR")]
        volume: PathBuf,
    },
    /// Make an ISO 9660 image of a volume through xorriso.
    Iso {
        /// Volume directory that holds volume.json.
        #[arg(value_name = "VOLUME-DIR")]
        volume: PathBuf,
        /// The image to write; <VOLUME-DIR>.iso beside it when absent.
        #[arg(long, short, value_name = "PATH")]
        output: Option<PathBuf>,
        /// A bootstrap directory to put beside the volume, as bootstrap/:
        /// the first disc of a new site.
        #[arg(long, value_name = "DIR")]
        bootstrap: Option<PathBuf>,
    },
    /// Print shell completions for agm.
    Completions {
        /// Shell to generate completions for; that of $SHELL when absent.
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
    agm_core::store::set_default_cache_bytes(cli.db_cache.saturating_mul(1024 * 1024));
    if let Some(online) = &cli.online.command {
        return run_online(online);
    }
    if let Some(offline) = &cli.offline.command {
        return run_offline(offline);
    }
    if let Some(both) = &cli.both.command {
        return run_both(both);
    }
    // No subcommand: the help, as a usage error.
    let help = <Cli as clap::CommandFactory>::command().render_help();
    write_stderr(help.to_string().trim_end());
    ExitCode::from(2)
}

fn run_online(commands: &OnlineSubcommands) -> ExitCode {
    match commands {
        OnlineSubcommands::Sync {
            online,
            ca_file,
            connect_to,
        } => run_sync(online, ca_file.as_deref(), *connect_to),
        OnlineSubcommands::Plan {
            reference_time,
            online,
        } => run_plan(online, reference_time.as_deref()),
        OnlineSubcommands::Export {
            channel,
            seed: _,
            to,
            volume_size,
            media,
            reference_time,
            online,
        } => {
            let kind = match channel {
                Some(name) => agm_online::release::ExportKind::Channel(name.clone()),
                None => agm_online::release::ExportKind::Seed,
            };
            run_export(
                online,
                &kind,
                to,
                volume_size.unwrap_or(0),
                *media,
                reference_time.as_deref(),
            )
        }
        OnlineSubcommands::Sign { volumes, key, at } => run_sign(volumes, key, at, false),
        OnlineSubcommands::Cosign { volumes, key, at } => run_sign(volumes, key, at, true),
        OnlineSubcommands::Statement(command) => run_statement(command),
        OnlineSubcommands::Config(ConfigCommands::Show { online }) => run_config_show(online),
        OnlineSubcommands::Bootstrap { to, key, binaries } => run_bootstrap(to, key, binaries),
        OnlineSubcommands::Keygen {
            user_id,
            secret,
            certificate,
            hedge,
        } => run_keygen(user_id, secret, certificate, *hedge),
    }
}

/// `agm serve`, from its arguments.
fn run_serve_command(command: &OfflineSubcommands) -> ExitCode {
    let OfflineSubcommands::Serve {
        store,
        listen,
        listen_http,
        no_http,
        print_dns,
        address,
        wishlist,
    } = command
    else {
        unreachable!("called for `agm serve` only");
    };
    run_serve(
        store,
        *listen,
        (!*no_http).then_some(*listen_http),
        *print_dns,
        *address,
        *wishlist,
    )
}

/// `agm serve`: print the DNS names, or serve.
fn run_serve(
    store: &Path,
    listen: std::net::SocketAddr,
    listen_http: Option<std::net::SocketAddr>,
    print_dns: Option<agm_serve::dns::DnsFormat>,
    address: Option<std::net::IpAddr>,
    wishlist: bool,
) -> ExitCode {
    if let (Some(format), Some(address)) = (print_dns, address) {
        return match site::dns(store, format, address) {
            Ok((text, skipped)) => {
                for name in skipped {
                    write_stderr(&format!("skipped {name:?}: not a DNS host name"));
                }
                finish(write_stdout(text.trim_end()))
            }
            Err(message) => fail(&message),
        };
    }
    match site::serve(store, listen, listen_http, wishlist) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error),
    }
}

fn run_offline(commands: &OfflineSubcommands) -> ExitCode {
    match commands {
        OfflineSubcommands::Init { site, store } => match site::init(store, site) {
            Ok((paths, fingerprint)) => {
                for path in paths {
                    writeln!(io::stdout(), "wrote {}", path.display()).ok();
                }
                // Client administrators check the trust file against it.
                writeln!(io::stdout(), "ca sha256 {fingerprint}").ok();
                writeln!(
                    io::stdout(),
                    "next: `agm trust add` the signer's certificate, and give clients {} with this fingerprint",
                    site::TRUST_SETUP_FILE
                )
                .ok();
                ExitCode::SUCCESS
            }
            Err(error) => fail(&error),
        },
        OfflineSubcommands::Trust(trust) => run_trust(trust),
        OfflineSubcommands::SelfUpdate {
            repository,
            path,
            store,
        } => run_self_update(store, repository, path.as_deref()),
        OfflineSubcommands::Subscribe { repository, store } => run_subscribe(repository, store),
        OfflineSubcommands::Unsubscribe { repository, store } => run_unsubscribe(repository, store),
        OfflineSubcommands::Import {
            volumes,
            store,
            no_verify,
            // Clap keeps it apart from volumes and --watch.
            drop_pending: _,
            pending_retention,
            expect_digest,
            watch,
            settle,
            interval,
            once,
        } => match volumes.as_slice() {
            [] if watch.is_some() => run_watch(
                watch.as_deref().unwrap_or(Path::new(".")),
                store,
                *settle,
                *interval,
                *once,
            ),
            [] => run_drop_pending(store),
            _ => run_import(
                volumes,
                store,
                !no_verify,
                *pending_retention,
                expect_digest.as_deref(),
            ),
        },
        OfflineSubcommands::Status { repository, store } => {
            run_status(repository.as_deref(), store)
        }
        OfflineSubcommands::Holes {
            repository,
            store,
            affected,
        } => run_holes(repository.as_deref(), *affected, store),
        OfflineSubcommands::Activate {
            repository,
            root,
            store,
        } => run_activate(repository, root, store),
        OfflineSubcommands::Gc {
            online: Some(online),
            ..
        } => run_online_gc(online),
        OfflineSubcommands::Gc { store, .. } => run_gc(store),
        OfflineSubcommands::Verify {
            online: Some(online),
            ca_file,
            connect_to,
            ..
        } => run_online_verify(online, ca_file.as_deref(), *connect_to),
        OfflineSubcommands::Verify { store, .. } => run_verify(store),
        OfflineSubcommands::Backup { store, to } => run_backup(store, to),
        OfflineSubcommands::Static { .. } => run_static(commands),
        OfflineSubcommands::Wishlist {
            store,
            from_log,
            host,
        } => match site::wishlist_from_log(store, from_log, host.as_deref()) {
            Ok(read) => finish(write_stdout(&read.summary())),
            Err(message) => fail(&message),
        },
        serve @ OfflineSubcommands::Serve { .. } => run_serve_command(serve),
    }
}

/// `agm static` and `agm static web-config`.
fn run_static(commands: &OfflineSubcommands) -> ExitCode {
    match commands {
        OfflineSubcommands::Static {
            command:
                Some(StaticCommands::WebConfig {
                    store,
                    to,
                    certs,
                    listen,
                    listen_http,
                    no_http,
                    access_log,
                    ..
                }),
            ..
        } => match web_config::nginx(&web_config::Nginx {
            store,
            to,
            certs,
            listen,
            listen_http: (!*no_http).then_some(listen_http.as_str()),
            access_log: access_log.as_deref(),
        }) {
            Ok(config) => {
                for host in &config.issued {
                    write_stderr(&format!("issued the certificate of {host}"));
                }
                finish(write_stdout(config.text.trim_end()))
            }
            Err(message) => fail(&message),
        },
        OfflineSubcommands::Static {
            store,
            to: Some(to),
            link,
            keep,
            ..
        } => match static_tree::write(store, to, *link, *keep) {
            Ok(written) => finish(write_stdout(&written.summary())),
            Err(message) => fail(&message),
        },
        OfflineSubcommands::Static { to: None, .. } => fail(&"agm static needs --to DIR"),
        _ => unreachable!("run_static is called for agm static"),
    }
}

fn run_trust(commands: &TrustCommands) -> ExitCode {
    match commands {
        TrustCommands::Add {
            path,
            label,
            at,
            groups,
            store,
        } => run_trust_add(path, label, at, groups, store),
        TrustCommands::SetPolicy { path, store } => run_trust_set_policy(path, store),
        TrustCommands::AcceptPolicy { store } => match trust_chain::accept_policy(store) {
            Ok((epoch, policy)) => finish(write_stdout(&format!("epoch {epoch}: policy {policy}"))),
            Err(message) => fail(&message),
        },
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
        BothSubcommands::Copy { volume, medium } => run_copy(volume, medium),
        BothSubcommands::Join { volume } => match media_cmds::join(volume) {
            Ok(done) => {
                for path in &done.bad {
                    write_stderr(&format!(
                        "{path}: its parts do not join to it; left as they are"
                    ));
                }
                let line = format!("{} files joined, {} bad", done.joined.len(), done.bad.len());
                if done.bad.is_empty() {
                    finish(write_stdout(&line))
                } else {
                    fail(&line)
                }
            }
            Err(message) => fail(&message),
        },
        BothSubcommands::Iso {
            volume,
            output,
            bootstrap,
        } => match media_cmds::iso(volume, output.as_deref(), bootstrap.as_deref(), "xorriso") {
            Ok(path) => finish(write_stdout(&format!("wrote {}", path.display()))),
            Err(message) => fail(&message),
        },
        BothSubcommands::Completions { shell } => match shell {
            Some(shell) => print_completions(*shell),
            // The shell of `$SHELL`, when it is one clap knows.
            None => match Shell::from_env() {
                Some(shell) => print_completions(shell),
                None => fail(&"no shell given, and $SHELL names none agm knows"),
            },
        },
    }
}

/// Make a consistent copy of the offline store and print its figures.
fn run_backup(store_dir: &Path, to_dir: &Path) -> ExitCode {
    match backup::run(store_dir, to_dir) {
        Ok(report) => finish(write_stdout(&report.summary())),
        Err(lines) => fail_lines(&lines),
    }
}

/// Copy a volume to another medium, check the copy and print its figures.
fn run_copy(volume_dir: &Path, medium_dir: &Path) -> ExitCode {
    match copy::run(volume_dir, medium_dir) {
        Ok(report) => finish(write_stdout(&report.summary())),
        Err(lines) => fail_lines(&lines),
    }
}

/// Import the volume in `volume_dir` and print one line per transition,
/// then the summary line (protocol §6).
/// A duration such as `90 days` or `P90D` (jiff's friendly or ISO 8601
/// form), positive.
fn parse_duration(text: &str) -> Result<jiff::SignedDuration, String> {
    let span: jiff::Span = text
        .parse()
        .map_err(|error| format!("{text:?} is not a duration: {error}"))?;
    let duration = span
        .to_duration(jiff::SpanRelativeTo::days_are_24_hours())
        .map_err(|error| format!("{text:?}: {error}"))?;
    if duration.is_positive() {
        Ok(duration)
    } else {
        Err(format!("{text:?} is not a positive duration"))
    }
}

/// Watch a landing directory (protocol §5.7): one pass with `once`,
/// otherwise a pass every `interval` until stopped.
fn run_watch(
    landing: &Path,
    store_dir: &Path,
    settle: jiff::SignedDuration,
    interval: jiff::SignedDuration,
    once: bool,
) -> ExitCode {
    let pause = interval.unsigned_abs();
    loop {
        match watch::pass(landing, store_dir, settle, jiff::Timestamp::now()) {
            Ok(events) => {
                for (name, event) in events {
                    match event {
                        watch::Event::Settling => {}
                        watch::Event::Imported(summary) => {
                            write_stdout(&format!("{name}: {summary}"));
                        }
                        watch::Event::Repaired(summary) => {
                            write_stdout(&format!("{name}: again, late files: {summary}"));
                        }
                        watch::Event::Refused(message) => {
                            write_stderr(&format!("{name}: {message}"));
                        }
                    }
                }
            }
            Err(message) => return fail(&message),
        }
        if once {
            return ExitCode::SUCCESS;
        }
        std::thread::sleep(pause);
    }
}

/// Drop the whole staging area (protocol §6.4).
fn run_drop_pending(store_dir: &Path) -> ExitCode {
    match ImportStore::open(store_dir).and_then(|store| store.drop_pending()) {
        Ok(count) => finish(write_stdout(&format!("dropped {count} staged blobs"))),
        Err(error) => fail(&error),
    }
}

fn run_import(
    paths: &[PathBuf],
    store_dir: &Path,
    verify: bool,
    pending_retention: jiff::SignedDuration,
    expect_digest: Option<&str>,
) -> ExitCode {
    let volume_dirs = match volume_dirs(paths) {
        Ok(dirs) => dirs,
        Err(message) => return fail(&message),
    };
    if volume_dirs.len() > 1 && expect_digest.is_some() {
        return fail(&"--expect-digest names one volume; import the others in their own run");
    }
    // Each volume in turn; one that fails does not stop the others, which
    // may not need it.
    let mut status = ExitCode::SUCCESS;
    for volume_dir in &volume_dirs {
        if volume_dirs.len() > 1 && !write_stdout(&volume_dir.display().to_string()) {
            return ExitCode::FAILURE;
        }
        let imported = check_digest(volume_dir, expect_digest)
            .and_then(|()| import::run(volume_dir, store_dir, verify));
        let ok = match imported {
            Ok(report) => print_import(&report),
            Err(message) => {
                write_stderr(&message);
                false
            }
        };
        if !ok {
            status = ExitCode::FAILURE;
        }
    }
    // Staged copies of what applied, and volumes that waited too long, go
    // (protocol §6.3 step 8, §6.4).
    match import::end_run(store_dir, jiff::Timestamp::now(), pending_retention) {
        Ok(pruned) if pruned.volumes > 0 => write_stderr(&format!(
            "dropped {} staged volumes older than the pending retention",
            pruned.volumes
        )),
        Ok(_) => {}
        Err(error) => return fail(&error),
    }
    status
}

/// Print what one import did; `false` when it failed, or its lines could
/// not be written.
fn print_import(report: &import::Report) -> bool {
    for line in &report.lines {
        if !write_stdout(line) {
            return false;
        }
    }
    if let Some(signer) = &report.signer {
        write_stderr(&format!("signed by {signer}"));
    }
    for note in &report.notes {
        write_stderr(note);
    }
    write_stdout(&report.summary()) && report.ok()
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
/// Scrub the online store: print `ok: <n> blobs, <b> bytes`, what was
/// repaired, and every problem that remains.
fn run_online_verify(
    dir: &Path,
    ca_file: Option<&Path>,
    connect_to: Option<std::net::SocketAddr>,
) -> ExitCode {
    let report = match message(agm_online::dir::Online::open(dir)).and_then(|online| {
        let engine = fetch_engine(ca_file, connect_to)?;
        message(agm_online::verify::verify(&online, &engine))
    }) {
        Ok(report) => report,
        Err(message) => return fail(&message),
    };
    for hash in &report.repaired {
        write_stderr(&format!("repaired {hash}: fetched again"));
    }
    if report.ok() {
        return finish(write_stdout(&format!(
            "ok: {} blobs, {} bytes",
            report.blobs, report.bytes
        )));
    }
    fail_lines(&report.problems)
}

/// Apply the online history retention and collect the online store.
fn run_online_gc(dir: &Path) -> ExitCode {
    let report = match agm_online::dir::Online::open(dir)
        .and_then(|online| agm_online::gc::gc(&online, jiff::Timestamp::now()))
    {
        Ok(report) => report,
        Err(message) => return fail(&message),
    };
    finish(write_stdout(&format!(
        "retired {} snapshots, forgot {}; kept {}, removed {} blobs ({} bytes)",
        report.retired, report.forgotten, report.kept, report.removed, report.bytes_freed
    )))
}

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
        // An apt repository's suites, dated, and a warning for each
        // expired one (B14): the site's own clock, as its clients use.
        let suites = match validity::suites(store_dir, repository) {
            Ok(suites) => suites,
            Err(message) => return fail(&message),
        };
        for line in validity::lines(&suites, jiff::Timestamp::now()) {
            let written = match line.strip_prefix("warning: ") {
                Some(_) => {
                    write_stderr(&line);
                    true
                }
                None => write_stdout(&line),
            };
            if !written {
                return ExitCode::FAILURE;
            }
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
/// store; with `affected`, what the holes of apt `repository` break.
fn run_holes(repository: Option<&str>, affected: bool, store_dir: &Path) -> ExitCode {
    if let (true, Some(repository)) = (affected, repository) {
        return match crate::holes::affected_lines(store_dir, repository) {
            Ok(lines) => print_lines(&lines),
            Err(message) => fail(&message),
        };
    }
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
fn run_trust_add(
    path: &Path,
    label: &str,
    at: &str,
    groups: &[String],
    store_dir: &Path,
) -> ExitCode {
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
    // The groups first: a group name is checked before the signer counts.
    if !groups.is_empty() {
        let (mut current, policy) = match read_policy(store_dir) {
            Ok(both) => both,
            Err(message) => return fail(&message),
        };
        for group in groups {
            current
                .groups
                .entry(group.clone())
                .or_default()
                .insert(fingerprint.clone());
        }
        // A round trip through the document checks the names.
        let checked = current
            .to_cjson()
            .and_then(|text| agm_sign::Groups::from_json(&text));
        if let Err(error) = checked.and_then(|groups| {
            save_policy(store_dir, &groups, &policy).map_err(agm_sign::Error::Trust)
        }) {
            return fail(&error);
        }
    }
    if let Err(message) = save_trust(store_dir, &trust) {
        return fail(&message);
    }
    finish(write_stdout(&fingerprint))
}

/// Install the verification policy in `path`, after checking it.
fn run_trust_set_policy(path: &Path, store_dir: &Path) -> ExitCode {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => return fail(&format!("reading {}: {error}", path.display())),
    };
    let policy = match agm_sign::Policy::from_json(&text) {
        Ok(policy) => policy,
        Err(error) => return fail(&format!("{}: {error}", path.display())),
    };
    let result = read_policy(store_dir).and_then(|(groups, _)| {
        for group in policy
            .accept
            .iter()
            .flat_map(|entry| &entry.all)
            .filter_map(|clause| clause.group.as_ref())
        {
            if !groups.groups.contains_key(group) {
                write_stderr(&format!("warning: no signer is in the group {group:?} yet"));
            }
        }
        save_policy(store_dir, &groups, &policy)
    });
    match result.and_then(|()| policy.to_cjson().map_err(|error| error.to_string())) {
        Ok(text) => finish(write_stdout(&text)),
        Err(message) => fail(&message),
    }
}

/// Print every signer of the trust store.
fn run_trust_list(store_dir: &Path) -> ExitCode {
    let trust = match read_trust(store_dir) {
        Ok(trust) => trust,
        Err(message) => return fail(&message),
    };
    let (groups, policy) = match read_policy(store_dir) {
        Ok(both) => both,
        Err(message) => return fail(&message),
    };
    let mut lines = trust_lines(&trust);
    for (name, members) in &groups.groups {
        let members: Vec<&str> = members.iter().map(String::as_str).collect();
        lines.push(format!("group {name}: {}", members.join(" ")));
    }
    match policy.to_cjson() {
        Ok(text) => lines.push(format!("policy {text}")),
        Err(error) => return fail(&error),
    }
    lines.push(format!("epoch {}", trust.epoch()));
    match trust_chain::pending(store_dir) {
        Ok(Some((statement, _))) => lines.push(format!(
            "waiting: the {} at epoch {}; `agm trust accept-policy` to apply it",
            statement.action.name(),
            statement.epoch
        )),
        Ok(None) => {}
        Err(message) => return fail(&message),
    }
    print_lines(&lines)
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

/// The directory of the site's groups and policy (protocol §9.2).
const TRUST_DIR: &str = "trust";

/// The groups file below [`TRUST_DIR`].
const GROUPS_FILE: &str = "groups.json";

/// The policy file below [`TRUST_DIR`].
const POLICY_FILE: &str = "policy.json";

/// Read the site's signer groups and verification policy: no groups, and
/// one signer with algorithm 30, when the files are absent.
///
/// Returns the message for stderr when a file cannot be read or parsed.
fn read_policy(store_dir: &Path) -> Result<(agm_sign::Groups, agm_sign::Policy), String> {
    let read = |name: &str| {
        let path = store_dir.join(TRUST_DIR).join(name);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Some((path, text))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("reading {}: {error}", path.display())),
        }
    };
    let groups = match read(GROUPS_FILE)? {
        Some((path, text)) => agm_sign::Groups::from_json(&text)
            .map_err(|error| format!("{}: {error}", path.display()))?,
        None => agm_sign::Groups::default(),
    };
    let policy = match read(POLICY_FILE)? {
        Some((path, text)) => agm_sign::Policy::from_json(&text)
            .map_err(|error| format!("{}: {error}", path.display()))?,
        None => agm_sign::Policy::default(),
    };
    Ok((groups, policy))
}

/// Write the site's groups and policy below `store_dir`.
fn save_policy(
    store_dir: &Path,
    groups: &agm_sign::Groups,
    policy: &agm_sign::Policy,
) -> Result<(), String> {
    let dir = store_dir.join(TRUST_DIR);
    fs::create_dir_all(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
    for (name, text) in [
        (GROUPS_FILE, groups.to_cjson()),
        (POLICY_FILE, policy.to_cjson()),
    ] {
        let text = text.map_err(|error| error.to_string())?;
        let path = dir.join(name);
        agm_core::fsio::write_atomic(&path, text.as_bytes())
            .map_err(|error| format!("writing {}: {error}", path.display()))?;
    }
    Ok(())
}

/// Write the trust store document below `store_dir`, creating the store
/// directory, through a temporary file and a rename.
fn save_trust(store_dir: &Path, trust: &TrustStore) -> Result<(), String> {
    let path = store_dir.join(TRUST_FILE);
    let text = trust.to_cjson().map_err(|error| error.to_string())?;
    if let Err(error) = fs::create_dir_all(store_dir) {
        return Err(format!("creating {}: {error}", store_dir.display()));
    }
    agm_core::fsio::write_atomic(&path, text.as_bytes())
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
/// Add or sign a trust statement in the online directory.
fn run_statement(command: &StatementCommands) -> ExitCode {
    match command {
        StatementCommands::Add {
            add,
            revoke,
            set_groups,
            set_policy,
            online,
        } => {
            let read = |path: &Path| {
                fs::read_to_string(path)
                    .map_err(|error| format!("reading {}: {error}", path.display()))
            };
            let statement = (|| {
                use agm_sign::{Action, Statement};
                let mut statement = Statement::new(0, Action::Add);
                if let Some(path) = add {
                    statement.cert = Some(read(path)?);
                } else if let Some(path) = revoke {
                    statement.action = Action::Revoke;
                    statement.cert = Some(read(path)?);
                } else if let Some(path) = set_groups {
                    statement.action = Action::SetGroups;
                    statement.groups = Some(
                        agm_sign::Groups::from_json(&read(path)?)
                            .map_err(|error| error.to_string())?,
                    );
                } else if let Some(path) = set_policy {
                    statement.action = Action::SetPolicy;
                    statement.policy = Some(
                        agm_sign::Policy::from_json(&read(path)?)
                            .map_err(|error| error.to_string())?,
                    );
                } else {
                    return Err(
                        "give one of --add, --revoke, --set-groups, --set-policy".to_string()
                    );
                }
                message(agm_online::statements::add(online, statement))
            })();
            match statement {
                Ok(statement) => finish(write_stdout(&format!(
                    "epoch {}: {}, unsigned; `agm statement sign --epoch {}`",
                    statement.epoch,
                    statement.action.name(),
                    statement.epoch
                ))),
                Err(message) => fail(&message),
            }
        }
        StatementCommands::Sign { epoch, key, online } => {
            let result = fs::read_to_string(key)
                .map_err(|error| format!("reading {}: {error}", key.display()))
                .and_then(|text| SigningKey::from_armored(&text).map_err(|error| error.to_string()))
                .and_then(|key| {
                    message(agm_online::statements::sign(online, *epoch, &key))
                        .map(|()| key.fingerprint())
                });
            match result {
                Ok(fingerprint) => finish(write_stdout(&format!(
                    "epoch {epoch}: signed by {fingerprint}"
                ))),
                Err(message) => fail(&message),
            }
        }
    }
}

/// The characters of a manual digest: 100 bits of SHA-256, beyond a
/// second-preimage search by whoever holds a signing key (modes.md §3.1).
const DIGEST_CHARS: usize = 20;

/// The short digest of `volume.json` an operator copies on paper: the
/// first 100 bits of its SHA-256 in Crockford base32, in four groups of
/// five, such as `7KQ2M-9XW4T-B3H8D-1RFZC`.
fn volume_digest(manifest: &[u8]) -> String {
    let encoded = agm_core::crockford::encode(Hash::of(manifest).as_bytes(), DIGEST_CHARS);
    encoded
        .as_bytes()
        .chunks(5)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// With `--expect-digest`, refuse a volume whose `volume.json` does not
/// have the digest the operator typed (modes.md §3.1).
fn check_digest(volume: &Path, expected: Option<&str>) -> Result<(), String> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let manifest = volume.join(VOLUME_FILE);
    let bytes =
        fs::read(&manifest).map_err(|error| format!("reading {}: {error}", manifest.display()))?;
    if digest_matches(expected, &bytes) {
        Ok(())
    } else {
        Err(format!(
            "digest-mismatch: volume.json has the digest {}, not {expected}",
            volume_digest(&bytes)
        ))
    }
}

/// Whether `expected`, as an operator typed it, is the digest of
/// `manifest`: case, hyphens, spaces and the look-alikes `O`, `I`, `L` do
/// not matter.
fn digest_matches(expected: &str, manifest: &[u8]) -> bool {
    let typed: String = expected
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .collect();
    agm_core::crockford::is_valid(&typed, DIGEST_CHARS)
        && agm_core::crockford::canonical(&typed) == volume_digest(manifest).replace('-', "")
}

/// Write the bootstrap directory (protocol §9.4) and print its hashes and
/// the signer's fingerprint, the values to send out of band.
fn run_bootstrap(to: &Path, key: &Path, binaries: &[String]) -> ExitCode {
    let binaries: Result<Vec<(String, PathBuf)>, String> = if binaries.is_empty() {
        std::env::current_exe()
            .map(|path| vec![(bootstrap::platform(), path)])
            .map_err(|error| format!("finding this agm: {error}"))
    } else {
        binaries
            .iter()
            .map(|text| {
                text.split_once('=')
                    .filter(|(platform, path)| !platform.is_empty() && !path.is_empty())
                    .map(|(platform, path)| (platform.to_string(), PathBuf::from(path)))
                    .ok_or_else(|| format!("--binary {text:?}: give <arch>-<os>=<path>"))
            })
            .collect()
    };
    let result = binaries.and_then(|binaries| {
        let text = fs::read_to_string(key)
            .map_err(|error| format!("reading {}: {error}", key.display()))?;
        let key = SigningKey::from_armored(&text).map_err(|error| error.to_string())?;
        bootstrap::write(to, &key, &binaries)
    });
    match result {
        Ok(written) => {
            let mut lines: Vec<String> = written
                .sums
                .iter()
                .map(|(name, hash)| format!("{}  {name}", hash.to_hex()))
                .collect();
            lines.push(format!("signer {}", written.fingerprint));
            lines.push(format!("wrote {}", written.dir.display()));
            print_lines(&lines)
        }
        Err(message) => fail(&message),
    }
}

/// Replace the running agm from the store (protocol §9.4).
fn run_self_update(store: &Path, repository: &str, path: Option<&str>) -> ExitCode {
    let target = match std::env::current_exe() {
        Ok(target) => target,
        Err(error) => return fail(&format!("finding this agm: {error}")),
    };
    match bootstrap::self_update(store, repository, path, &bootstrap::platform(), &target) {
        Ok(bootstrap::Updated::Current(hash)) => {
            finish(write_stdout(&format!("agm is current ({hash})")))
        }
        Ok(bootstrap::Updated::Replaced { path, hash }) => finish(write_stdout(&format!(
            "replaced {} with {path} ({hash})",
            target.display()
        ))),
        Err(message) => fail(&message),
    }
}

/// The message of an online error, for stderr: `agm-online` returns typed
/// errors, and the binary prints them (DESIGN §11.2).
fn message<T>(result: Result<T, agm_online::Error>) -> Result<T, String> {
    result.map_err(|error| error.to_string())
}

/// Parse a media profile for `--media` (protocol §5.8).
fn parse_media(text: &str) -> Result<agm_export::media::Media, String> {
    agm_export::media::Media::parse(text, |size| message(agm_online::config::parse_size(size)))
}

/// Generate a signing key, write its secret key and certificate, and
/// print its fingerprint. Neither file may exist already.
fn run_keygen(user_id: &str, secret: &Path, certificate: &Path, hedge: bool) -> ExitCode {
    for path in [secret, certificate] {
        if path.exists() {
            return fail(&format!("{} exists; not replacing it", path.display()));
        }
    }
    let generated = if hedge {
        SigningKey::generate_hedged(user_id)
    } else {
        SigningKey::generate(user_id)
    };
    let key = match generated {
        Ok(key) => key,
        Err(error) => return fail(&error),
    };
    let (armored_secret, armored_certificate) = match key
        .to_armored()
        .and_then(|secret| Ok((secret, key.certificate_armored()?)))
    {
        Ok(both) => both,
        Err(error) => return fail(&error),
    };
    if let Err(error) = write_new(secret, armored_secret.as_bytes(), 0o600) {
        return fail(&format!("writing {}: {error}", secret.display()));
    }
    if let Err(error) = write_new(certificate, armored_certificate.as_bytes(), 0o644) {
        return fail(&format!("writing {}: {error}", certificate.display()));
    }
    finish(write_stdout(&key.fingerprint()))
}

/// Write `bytes` to a new file at `path` with Unix permissions `mode`,
/// failing if the file exists.
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The volume directories `paths` name, in the order given: a path that
/// holds `volume.json` is one; any other stands for the volumes directly
/// inside it, in name order (protocol §6).
///
/// # Errors
/// Returns the message for stderr when a path cannot be read or holds no
/// volume.
fn volume_dirs(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut dirs = Vec::new();
    for path in paths {
        if path.join(VOLUME_FILE).is_file() {
            dirs.push(path.clone());
            continue;
        }
        let entries =
            fs::read_dir(path).map_err(|error| format!("reading {}: {error}", path.display()))?;
        let mut inside = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| format!("reading {}: {error}", path.display()))?;
            if entry.path().join(VOLUME_FILE).is_file() {
                inside.push(entry.path());
            }
        }
        if inside.is_empty() {
            return Err(format!(
                "{} holds no {VOLUME_FILE}, and no volume directory",
                path.display()
            ));
        }
        inside.sort();
        dirs.extend(inside);
    }
    Ok(dirs)
}

/// Sign each volume's `volume.json`, replacing `volume.json.sig`, or with
/// `cosign` append to it: the existing file must hold a signature, and none
/// by this key. Stops at the first volume that fails.
fn run_sign(paths: &[PathBuf], key: &Path, at: &str, cosign: bool) -> ExitCode {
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
    let volumes = match volume_dirs(paths) {
        Ok(volumes) => volumes,
        Err(message) => return fail(&message),
    };
    for volume_dir in &volumes {
        let printed = match sign_volume(volume_dir, &key, cosign) {
            // Several volumes: each one's lines under its name.
            Ok(text) if volumes.len() > 1 => format!("{}\n{text}", volume_dir.display()),
            Ok(text) => text,
            Err(message) => return fail(&message),
        };
        if !write_stdout(&printed) {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Sign, or with `cosign` add a signature to, the volume in `volume_dir`,
/// and return what to print: the signature's size, the signer and the
/// digest.
fn sign_volume(volume_dir: &Path, key: &SigningKey, cosign: bool) -> Result<String, String> {
    let manifest = volume_dir.join(VOLUME_FILE);
    let bytes =
        fs::read(&manifest).map_err(|error| format!("reading {}: {error}", manifest.display()))?;
    let path = volume_dir.join(SIGNATURE_FILE);
    let mut file = Vec::new();
    if cosign {
        file = fs::read(&path).map_err(|error| {
            format!(
                "reading {}: {error}; `agm sign` the volume first",
                path.display()
            )
        })?;
        let certificate = key
            .certificate_armored()
            .map_err(|error| error.to_string())?;
        match agm_sign::verify_detached(&file, &bytes, &certificate, &[]) {
            Ok(_) => {
                return Err(format!(
                    "{} already holds a signature by {}",
                    path.display(),
                    key.fingerprint()
                ));
            }
            Err(agm_sign::Error::NotSignedByCertificate) => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    file.extend(
        key.sign_detached(&bytes)
            .map_err(|error| error.to_string())?,
    );
    if file.len() > agm_sign::MAX_SIGNATURE {
        return Err(format!(
            "{} would exceed {} bytes",
            path.display(),
            agm_sign::MAX_SIGNATURE
        ));
    }
    let signature = file;
    agm_core::fsio::write_atomic(&path, &signature)
        .map_err(|error| format!("writing {}: {error}", path.display()))?;
    // The digest an operator may carry to the offline side on paper
    // (modes.md §3.1, `agm import --expect-digest`).
    Ok(format!(
        "signed {} bytes as {}\ndigest {}",
        signature.len(),
        key.fingerprint(),
        volume_digest(&bytes)
    ))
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

/// Report `error` on stderr and fail.
fn fail(error: &impl std::fmt::Display) -> ExitCode {
    write_stderr(&error.to_string());
    ExitCode::FAILURE
}

/// Print every line to stderr and fail.
fn fail_lines(lines: &[String]) -> ExitCode {
    for line in lines {
        write_stderr(line);
    }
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

/// The reference time of a run: `given`, checked, or now to the second.
fn reference_time(given: Option<&str>) -> Result<String, String> {
    match given {
        Some(text) if is_rfc3339_utc(text) => Ok(text.to_string()),
        Some(text) => Err(format!(
            "--reference-time {text:?} is not RFC 3339 UTC (YYYY-MM-DDTHH:MM:SSZ)"
        )),
        None => jiff::Timestamp::from_second(jiff::Timestamp::now().as_second())
            .map(|now| now.to_string())
            .map_err(|error| error.to_string()),
    }
}

/// The fetch engine of `agm sync` and `agm verify --online` over the
/// HTTPS client (decision 39).
fn fetch_engine(
    ca_file: Option<&Path>,
    connect_to: Option<std::net::SocketAddr>,
) -> Result<agm_fetch::Engine<agm_fetch::HttpFetcher>, String> {
    let client = agm_fetch::HttpFetcher::new(ca_file, connect_to)?;
    agm_fetch::Engine::new(client).map_err(|error| format!("starting the fetch runtime: {error}"))
}

fn run_sync(
    dir: &Path,
    ca_file: Option<&Path>,
    connect_to: Option<std::net::SocketAddr>,
) -> ExitCode {
    let result = message(agm_online::dir::Online::open(dir)).and_then(|online| {
        let engine = fetch_engine(ca_file, connect_to)?;
        message(agm_online::sync::sync(
            &online,
            jiff::Timestamp::now(),
            &engine,
        ))
    });
    match result {
        Ok(report) => {
            for failure in &report.failed {
                writeln!(io::stderr(), "agm: {failure}").ok();
            }
            for note in &report.notes {
                writeln!(io::stdout(), "{note}").ok();
            }
            writeln!(
                io::stdout(),
                "fetched {}, unchanged {}, failed {}",
                report.fetched,
                report.unchanged,
                report.failed.len()
            )
            .ok();
            if report.failed.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => fail(&error),
    }
}

fn run_config_show(dir: &Path) -> ExitCode {
    // The configuration alone: the store is not opened, so this runs
    // beside a sync.
    let path = dir.join(agm_online::config::CONFIG_FILE);
    let result = std::fs::read_to_string(&path)
        .map_err(|error| format!("reading {}: {error}", path.display()))
        .and_then(|text| {
            agm_online::config::Config::parse(&text)
                .map_err(|error| format!("{}: {error}", path.display()))
        });
    match result {
        Ok(config) => {
            write!(io::stdout(), "{}", config.show()).ok();
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

fn run_plan(dir: &Path, given: Option<&str>) -> ExitCode {
    let result = reference_time(given).and_then(|time| {
        message(
            agm_online::dir::Online::open(dir)
                .and_then(|online| agm_online::release::plan(&online, &time)),
        )
    });
    match result {
        Ok(lines) => {
            for line in lines {
                writeln!(io::stdout(), "{line}").ok();
            }
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

fn run_export(
    dir: &Path,
    kind: &agm_online::release::ExportKind,
    to: &Path,
    volume_size: u64,
    media: Option<agm_export::media::Media>,
    given: Option<&str>,
) -> ExitCode {
    let result = reference_time(given).and_then(|time| {
        message(agm_online::dir::Online::open(dir).and_then(|online| {
            agm_online::release::export_to(&online, kind, to, &time, volume_size, media)
        }))
    });
    match result {
        Ok(volumes) => {
            for built in &volumes {
                for transition in &built.manifest.transitions {
                    let what = if transition.is_carry() {
                        "carry for"
                    } else {
                        "to"
                    };
                    writeln!(
                        io::stdout(),
                        "{} {what} #{}: {} files",
                        transition.repository,
                        transition.result.seq,
                        transition.files.len()
                    )
                    .ok();
                }
                writeln!(io::stdout(), "wrote {}", built.path.display()).ok();
            }
            writeln!(io::stdout(), "sign each volume with `agm sign`").ok();
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

#[allow(clippy::missing_panics_doc, reason = "tests assert, which fail loudly")]
#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;

    use agm_archive::options::ArchiveFormat;
    use agm_archive::writer::ArchiveWriter;
    use agm_core::naming::{self, Category};
    use agm_core::root::{Kind, Root};
    use agm_core::tree::{Entry, Node};
    use agm_core::volume::{Base, File, FileKind, Transition};
    use agm_export::{BlobSource, VolumePlan, WriteOptions, write_volume};

    use super::*;

    const ADDED_AT: &str = "2026-12-10T00:00:00Z";
    const REVOKED_AT: &str = "2026-12-11T00:00:00Z";
    const FIXTURE_BUNDLE: &str = "20261208T1947Z-3f2a9c1e";
    const FIXTURE_CREATED: &str = "2026-12-08T19:47:50Z";
    const FIXTURE_REPOSITORY: &str = "crates-top5000";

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
                            ..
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
                            to,
                            ..
                        }),
                    },
                    ..
                }) if channel == "weekly" && to == Path::new("/media/x")
            ),
            "`agm export --channel weekly --to /media/x` should parse"
        );
    }

    #[test]
    fn parses_export_volume_size() {
        let parsed = Cli::try_parse_from([
            "agm",
            "export",
            "--seed",
            "--to",
            "/media/x",
            "--volume-size",
            "4.7GB",
        ]);
        assert!(
            matches!(
                parsed,
                Ok(Cli {
                    online: OnlineCommands {
                        command: Some(OnlineSubcommands::Export {
                            volume_size: Some(4_700_000_000),
                            ..
                        }),
                    },
                    ..
                })
            ),
            "`--volume-size 4.7GB` should parse"
        );
        assert!(
            Cli::try_parse_from([
                "agm",
                "export",
                "--seed",
                "--to",
                "x",
                "--volume-size",
                "4.7XB"
            ])
            .is_err()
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
                            volumes,
                            store,
                            no_verify: false,
                            drop_pending: false,
                            pending_retention,
                            expect_digest: None,
                            ..
                        }),
                    },
                    ..
                }) if volumes == [std::path::Path::new("/media/x")]
                    && pending_retention == jiff::SignedDuration::from_hours(90 * 24)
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
                            volumes,
                            store,
                            no_verify: true,
                            ..
                        }),
                    },
                    ..
                }) if volumes == [std::path::Path::new("/media/x")]
                    && store == std::path::Path::new("/srv/agm")
            ),
            "`agm import <volume-dir> --store <dir> --no-verify` should parse"
        );
        // The volume directory is required, unless dropping what waits.
        assert!(Cli::try_parse_from(["agm", "import"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["agm", "import", "--drop-pending"]),
            Ok(Cli {
                offline:
                    OfflineCommands {
                        command:
                            Some(OfflineSubcommands::Import {
                                ref volumes,
                                drop_pending: true,
                                ..
                            }),
                    },
                ..
            }) if volumes.is_empty()
        ));
        assert!(Cli::try_parse_from(["agm", "import", "x", "--drop-pending"]).is_err());
        assert!(
            Cli::try_parse_from(["agm", "import", "x", "--pending-retention", "2 weeks"]).is_ok()
        );
        assert!(Cli::try_parse_from(["agm", "import", "x", "--pending-retention", "0s"]).is_err());
    }

    #[test]
    fn parses_verify_with_store() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "verify", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Verify { store, online: None, .. }),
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
                        command: Some(OfflineSubcommands::Verify { store, online: None, .. }),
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
                        command: Some(OfflineSubcommands::Gc { store, online: None }),
                    },
                    ..
                }) if store == std::path::Path::new("/srv/agm")
            ),
            "`agm gc --store /srv/agm` should parse"
        );
        assert!(matches!(
            Cli::try_parse_from(["agm", "gc", "--online", "/srv/online"]),
            Ok(Cli {
                offline: OfflineCommands {
                    command: Some(OfflineSubcommands::Gc { online: Some(online), .. }),
                },
                ..
            }) if online == std::path::Path::new("/srv/online")
        ));
        assert!(Cli::try_parse_from(["agm", "gc", "--online", "a", "--store", "b"]).is_err());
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
                            affected: false,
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
                            affected: false,
                        }),
                    },
                    ..
                }) if repository == "pypi" && store == std::path::Path::new("/srv/agm")
            ),
            "`agm holes pypi --store /srv/agm` should parse"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "holes", "deb", "--affected"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Holes {
                            repository: Some(repository),
                            affected: true,
                            ..
                        }),
                    },
                    ..
                }) if repository == "deb"
            ),
            "`agm holes deb --affected` should parse"
        );
        assert!(
            Cli::try_parse_from(["agm", "holes", "--affected"]).is_err(),
            "--affected needs a repository"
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
                            ..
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
                        command: Some(OnlineSubcommands::Sign { volumes, key, at }),
                    },
                    ..
                }) if volumes == [std::path::Path::new("/media/agm-bundle-v1")]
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
            overlay: None,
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

        assert_eq!(run_holes(None, false, &root), ExitCode::SUCCESS);
        assert_eq!(run_holes(Some("pypi"), false, &root), ExitCode::SUCCESS);
        assert_eq!(run_holes(Some("cargo"), false, &root), ExitCode::FAILURE);
        // `--affected` of a repository with no live snapshot fails.
        assert_eq!(run_holes(Some("pypi"), true, &root), ExitCode::FAILURE);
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
    fn trust_groups_and_policy_are_set_offline() {
        let root = temp_dir("trust-policy");
        let key = SigningKey::generate("AGM Test <group@example.com>").expect("generate");
        let certificate_path = root.join("signer.pgp");
        fs::create_dir_all(&root).expect("create");
        fs::write(&certificate_path, key.certificate_armored().expect("armor")).expect("write");
        let groups = ["build".to_string(), "security".to_string()];
        assert_eq!(
            run_trust_add(&certificate_path, "a", ADDED_AT, &groups, &root),
            ExitCode::SUCCESS
        );
        let (read, policy) = read_policy(&root).expect("read");
        assert!(read.contains("build", &key.fingerprint()));
        assert!(read.contains("security", &key.fingerprint()));
        assert_eq!(policy, agm_sign::Policy::default());
        let file = root.join("policy.json");
        fs::write(
            &file,
            r#"{"agm":"trust-policy/1","accept":[{"all":[
               {"group":"build","signers":1,"algorithms":[30]},
               {"group":"security","signers":1,"algorithms":[30]}]}]}"#,
        )
        .expect("write");
        assert_eq!(run_trust_set_policy(&file, &root), ExitCode::SUCCESS);
        assert_eq!(read_policy(&root).expect("read").1.accept[0].all.len(), 2);
        // An invalid policy and an invalid group name change nothing.
        fs::write(&file, r#"{"agm":"trust-policy/1","accept":[]}"#).expect("write");
        assert_eq!(run_trust_set_policy(&file, &root), ExitCode::FAILURE);
        assert_eq!(read_policy(&root).expect("read").1.accept[0].all.len(), 2);
        let other = SigningKey::generate("Other <group2@example.com>").expect("generate");
        fs::write(
            &certificate_path,
            other.certificate_armored().expect("armor"),
        )
        .expect("write");
        assert_eq!(
            run_trust_add(
                &certificate_path,
                "b",
                ADDED_AT,
                &["Bad Name".to_string()],
                &root
            ),
            ExitCode::FAILURE
        );
        assert_eq!(read_trust(&root).expect("read").fingerprints().len(), 1);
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
            run_trust_add(&certificate_path, "bootstrap", ADDED_AT, &[], &root),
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
            run_trust_add(&certificate_path, "again", ADDED_AT, &[], &root),
            ExitCode::FAILURE
        );
        let broken = root.join("broken.pgp");
        fs::write(&broken, "not an armored certificate").expect("write the file");
        assert_eq!(
            run_trust_add(&broken, "bootstrap", ADDED_AT, &[], &root),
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
    fn a_manual_digest_is_short_and_forgiving_to_copy() {
        let manifest = br#"{"agm":"volume/1"}"#;
        let digest = volume_digest(manifest);
        assert_eq!(digest.len(), 23, "{digest}");
        assert_eq!(digest.matches('-').count(), 3, "{digest}");
        assert!(digest_matches(&digest, manifest));
        // As an operator types it back.
        let typed = digest
            .to_lowercase()
            .replace('-', " ")
            .replace('0', "o")
            .replace('1', "l");
        assert!(digest_matches(&typed, manifest), "{typed}");
        assert!(!digest_matches(&digest, b"{}"));
        assert!(
            !digest_matches(&digest[..17], manifest),
            "a prefix is not enough"
        );
        assert!(!digest_matches("", manifest));
        // Spec check: the first 100 bits of SHA-256, most significant first.
        let expected = agm_core::crockford::encode(Hash::of(manifest).as_bytes(), 20);
        assert_eq!(digest.replace('-', ""), expected);
    }

    #[test]
    fn keygen_writes_a_key_that_signs_and_never_replaces_a_file() {
        let root = temp_dir("keygen");
        fs::create_dir_all(&root).expect("create");
        let (secret, certificate) = (root.join("k.pgp"), root.join("k.cert"));
        assert_eq!(
            run_keygen("Hedged <keygen@example.com>", &secret, &certificate, true),
            ExitCode::SUCCESS
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&secret).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let key = SigningKey::from_armored(&fs::read_to_string(&secret).expect("read"))
            .expect("parse the secret key");
        assert!(key.is_hedged());
        let trusted = TrustedKey::from_certificate(
            &fs::read_to_string(&certificate).expect("read"),
            "k",
            ADDED_AT,
        )
        .expect("the certificate verifies");
        assert_eq!(trusted.fingerprint, key.fingerprint());
        // `agm sign` with it satisfies the hash-only hedge.
        let volume = root.join("volume");
        fs::create_dir_all(&volume).expect("create");
        fs::write(volume.join(VOLUME_FILE), b"{}").expect("write");
        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &secret, ADDED_AT, false),
            ExitCode::SUCCESS
        );
        let file = fs::read(volume.join(SIGNATURE_FILE)).expect("read");
        let certificate_text = fs::read_to_string(&certificate).expect("read");
        agm_sign::verify_detached(&file, b"{}", &certificate_text, &[30, 32]).expect("verify");
        // Neither file is ever replaced.
        let before = fs::read(&secret).expect("read");
        assert_eq!(
            run_keygen(
                "Other <o@example.com>",
                &secret,
                &root.join("new.cert"),
                false
            ),
            ExitCode::FAILURE
        );
        assert_eq!(fs::read(&secret).expect("read"), before);
        assert!(!root.join("new.cert").exists());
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

        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &key_path, ADDED_AT, false),
            ExitCode::SUCCESS
        );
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

        // Several volumes at once, each signed: a directory that holds
        // volumes stands for them (protocol §6).
        let medium = root.join("medium");
        let others = [medium.join("agm-x-v1"), medium.join("agm-x-v2")];
        for (n, other) in others.iter().enumerate() {
            fs::create_dir_all(other).expect("create");
            fs::write(other.join(VOLUME_FILE), format!("{{\"n\":{n}}}")).expect("write");
        }
        assert_eq!(
            run_sign(&[medium], &key_path, ADDED_AT, false),
            ExitCode::SUCCESS
        );
        for (n, other) in others.iter().enumerate() {
            let signature = fs::read(other.join(SIGNATURE_FILE)).expect("read");
            let certificate = key.certificate_armored().expect("armor");
            agm_sign::verify_detached(
                &signature,
                format!("{{\"n\":{n}}}").as_bytes(),
                &certificate,
                &[],
            )
            .expect("verify");
        }

        // A volume that is not there and a time that is not RFC 3339 UTC are
        // refused.
        assert_eq!(
            run_sign(&[root.join("absent")], &key_path, ADDED_AT, false),
            ExitCode::FAILURE
        );
        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &key_path, "tomorrow", false),
            ExitCode::FAILURE
        );

        // A cosignature is appended, once per key.
        let other = SigningKey::generate("Other <cosign@example.com>").expect("generate");
        let other_path = root.join("cosigner.pgp");
        fs::write(&other_path, other.to_armored().expect("armor")).expect("write the key");
        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &key_path, ADDED_AT, true),
            ExitCode::FAILURE
        );
        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &other_path, ADDED_AT, true),
            ExitCode::SUCCESS
        );
        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &other_path, ADDED_AT, true),
            ExitCode::FAILURE
        );
        let file = fs::read(volume.join(SIGNATURE_FILE)).expect("read the signatures");
        for signer in [&key, &other] {
            let certificate = signer.certificate_armored().expect("armor");
            agm_sign::verify_detached(&file, manifest, &certificate, &[30]).expect("verify");
        }
        // `agm cosign` needs a signature to add to.
        fs::remove_file(volume.join(SIGNATURE_FILE)).expect("remove");
        assert_eq!(
            run_sign(std::slice::from_ref(&volume), &other_path, ADDED_AT, true),
            ExitCode::FAILURE
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// An in-memory blob source for a volume built by a test.
    #[derive(Debug, Default)]
    struct Memory {
        blobs: BTreeMap<Hash, Vec<u8>>,
    }

    impl Memory {
        /// Store `bytes` and return their hash.
        fn put(&mut self, bytes: &[u8]) -> Hash {
            let hash = Hash::of(bytes);
            self.blobs.insert(hash, bytes.to_vec());
            hash
        }
    }

    impl BlobSource for Memory {
        fn blob(&self, hash: &Hash) -> Result<Option<Vec<u8>>, agm_export::Error> {
            Ok(self.blobs.get(hash).cloned())
        }

        fn blobs(&self) -> Result<Vec<Hash>, agm_export::Error> {
            Ok(self.blobs.keys().copied().collect())
        }
    }

    /// One small volume and the logical path of its payload file.
    struct VolumeFixture {
        built: agm_export::BuiltVolume,
        payload: String,
    }

    /// Build one volume with one payload file and one structural index file.
    fn build_volume(dir: &Path) -> VolumeFixture {
        let mut source = Memory::default();
        let payload_bytes: &[u8] = b"crate bytes";
        let payload = source.put(payload_bytes);
        let payload_size = u64::try_from(payload_bytes.len()).expect("the size fits");
        let payload_path = naming::logical_path(
            Category::Payload,
            &payload,
            "serde-1.0.210.crate",
            None,
            false,
        );
        let index_bytes: &[u8] = b"Package: serde\nVersion: 1.0.210\n";
        let index = source.put(index_bytes);
        let index_size = u64::try_from(index_bytes.len()).expect("the size fits");
        let mut entries = vec![
            Entry::file("serde-1.0.210.crate", payload, payload_size),
            Entry::file("Packages", index, index_size),
        ];
        entries.sort_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
        let tree = source.put(&Node::Directory(entries).encode().expect("encode the tree"));
        let root = Root {
            repository: FIXTURE_REPOSITORY.to_string(),
            kind: Kind::Cargo,
            seq: 1,
            created: FIXTURE_CREATED.to_string(),
            upstream_point: "index".to_string(),
            parent: None,
            tree,
            files: 2,
            bytes: payload_size + index_size,
            view: None,
        };
        let root_hash = source.put(root.to_cjson().expect("render the root").as_bytes());
        assert_eq!(root.id().expect("hash the root"), root_hash);
        let transition = Transition {
            repository: FIXTURE_REPOSITORY.to_string(),
            bases: vec![None],
            result: Base {
                seq: 1,
                root: root_hash,
            },
            keep: vec![root_hash],
            needs: Vec::new(),
            files: vec![File {
                kind: FileKind::Blob,
                path: payload_path.clone(),
                sha256: payload,
                size: payload_size,
                repo: None,
                prerequisites: Vec::new(),
                tips: Vec::new(),
            }],
        };
        let plan = VolumePlan {
            bundle: FIXTURE_BUNDLE.to_string(),
            volume: 1,
            volumes: 1,
            created: FIXTURE_CREATED.to_string(),
            transitions: vec![transition],
            structural: BTreeSet::from([root_hash, tree, index]),
            trust: Vec::new(),
        };
        let built = write_volume(plan.clone(), &source, dir, &WriteOptions::default())
            .expect("write the volume");
        crate::test_signing::sign(&built.path);
        VolumeFixture {
            built,
            payload: payload_path,
        }
    }

    #[test]
    fn backup_copies_a_store_that_verifies() {
        let store = temp_dir("backup-store");
        let to = temp_dir("backup-to");
        let volume = temp_dir("backup-volume");
        let fixture = build_volume(&volume);
        assert_eq!(run_subscribe(FIXTURE_REPOSITORY, &store), ExitCode::SUCCESS);
        crate::test_signing::trust(&store);
        let imported = import::run(&fixture.built.path, &store, true).expect("import the volume");
        assert!(imported.ok(), "{:?}", imported.notes);

        let report = backup::run(&store, &to).expect("back up the store");
        assert_eq!(report.repositories, 1);
        // The fixture is a cargo snapshot, so its overlay's tree is stored
        // too (A8).
        assert_eq!(report.blobs, 5, "root, tree, index, payload and overlay");
        assert!(report.bytes > 0, "{}", report.bytes);
        assert_eq!(
            report.summary(),
            format!("backup: 5 blobs, {} bytes, 1 repositories", report.bytes)
        );

        // The copy opens, verifies, and holds the same state document byte
        // for byte.
        let copy = ImportStore::open(&to).expect("open the copy");
        let verified = copy.verify().expect("verify the copy");
        assert!(verified.ok(), "{:?}", verified.problems);
        drop(copy);
        let state = format!("{FIXTURE_REPOSITORY}.json");
        assert_eq!(
            fs::read(store.join(STATE_DIR).join(&state)).expect("read the source state"),
            fs::read(to.join(STATE_DIR).join(&state)).expect("read the copied state")
        );
        assert!(to.join("store/store.redb").is_file());

        let _ = fs::remove_dir_all(&store);
        let _ = fs::remove_dir_all(&to);
        let _ = fs::remove_dir_all(&volume);
    }

    #[test]
    fn backup_refuses_a_non_empty_destination() {
        let store = temp_dir("backup-full-store");
        let to = temp_dir("backup-full-to");
        assert_eq!(run_subscribe(FIXTURE_REPOSITORY, &store), ExitCode::SUCCESS);
        fs::create_dir_all(&to).expect("create the destination");
        fs::write(to.join("keep.txt"), b"keep").expect("write the destination");

        let errors = backup::run(&store, &to).expect_err("the destination is not empty");
        assert!(
            errors.iter().any(|line| line.contains("not empty")),
            "{errors:?}"
        );
        // Nothing was written: the destination still holds only its file and
        // no temporary directory was left behind.
        assert_eq!(
            fs::read(to.join("keep.txt")).expect("read the destination"),
            b"keep"
        );
        assert!(!to.join(agm_import::import::STORE_DIR).exists());
        let mut temporary = to.file_name().expect("a destination name").to_os_string();
        temporary.push(".tmp");
        assert!(!to.with_file_name(temporary).exists());

        let _ = fs::remove_dir_all(&store);
        let _ = fs::remove_dir_all(&to);
    }

    #[test]
    fn copy_writes_and_verifies_a_volume() {
        let volume = temp_dir("copy-volume");
        let medium = temp_dir("copy-medium");
        let fixture = build_volume(&volume);

        let report = copy::run(&fixture.built.path, &medium).expect("copy the volume");
        let name = fixture.built.path.file_name().expect("a volume name");
        let copy = medium.join(name);
        assert!(copy.join(VOLUME_FILE).is_file());
        assert!(copy.join("README.txt").is_file());
        assert!(copy.join("payload/0001.zip").is_file());
        assert!(copy.join("meta/0001.zip").is_file());
        assert!(
            copy.join(SIGNATURE_FILE).is_file(),
            "the signature travels too"
        );
        assert_eq!(report.files, 5);
        assert!(report.bytes > 0, "{}", report.bytes);
        assert_eq!(report.entries, 4, "one payload file and three meta entries");
        assert_eq!(
            report.summary(),
            format!("copied 5 files, {} bytes; verified 4 entries", report.bytes)
        );

        let _ = fs::remove_dir_all(&volume);
        let _ = fs::remove_dir_all(&medium);
    }

    #[test]
    fn copy_reports_a_corrupted_payload_file() {
        let volume = temp_dir("copy-bad-volume");
        let medium = temp_dir("copy-bad-medium");
        let fixture = build_volume(&volume);

        // The same logical path, other bytes of the same length: the copy
        // succeeds but the re-read does not match the manifest.
        let mut writer = ArchiveWriter::create(
            fixture.built.path.join("payload/0001.zip"),
            ArchiveFormat::Zip,
        )
        .expect("rewrite the payload archive");
        writer
            .add(&fixture.payload, b"crate bytez")
            .expect("add the altered file");
        writer.finish().expect("finish the payload archive");

        let errors = copy::run(&fixture.built.path, &medium).expect_err("the payload differs");
        assert!(
            errors.iter().any(|line| line.contains(&fixture.payload)),
            "{errors:?}"
        );

        let _ = fs::remove_dir_all(&volume);
        let _ = fs::remove_dir_all(&medium);
    }
}
