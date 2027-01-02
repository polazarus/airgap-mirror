//! Command-line interface for `agm`.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use agm_core::root::is_rfc3339_utc;
use agm_import::ImportStore;
use agm_sign::SigningKey;
use clap::{Args, CommandFactory, Parser, Subcommand};
use clap_complete::Shell;

use agm_site::{
    backup, bootstrap, copy, import, media as media_cmds, site, state, static_tree, trust,
    trust_chain, volume, watch, web_config,
};

/// The offline store directory when `--store` is not given.
const DEFAULT_STORE: &str = "./agm-store";

/// `agm static --link`: how the static tree's files refer to the pool.
#[derive(Clone, Copy, clap::ValueEnum)]
enum LinkArg {
    /// A hard link: no second copy; pool and tree on one file system.
    Hardlink,
    /// A copy, cloned where the file system can.
    Copy,
}

impl From<LinkArg> for static_tree::Link {
    fn from(link: LinkArg) -> Self {
        match link {
            LinkArg::Hardlink => Self::Hardlink,
            LinkArg::Copy => Self::Copy,
        }
    }
}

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
        /// Print the planner's report of each repository (sizes, what was
        /// chosen, what was cut and why) and record nothing.
        #[arg(long, conflicts_with = "explain")]
        dry_run: bool,
        /// Print why one package is in or out of each repository's plan,
        /// and record nothing.
        #[arg(long, value_name = "PACKAGE")]
        explain: Option<String>,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
    },
    /// Export a channel release or seed to a transfer medium.
    Export {
        /// Channel to export, for example weekly.
        #[arg(
            long,
            conflicts_with_all = ["seed", "catch_up"],
            required_unless_present_any = ["seed", "catch_up"]
        )]
        channel: Option<String>,
        /// Export a seed instead of a channel release.
        #[arg(long, conflicts_with_all = ["channel", "catch_up"])]
        seed: bool,
        /// Export catch-ups for what a site sent: files of state and
        /// repair lines as its `agm status` printed them, or its report,
        /// with its have list for a recovery. Each repository goes from
        /// the snapshot it names to the latest. The files are read, not
        /// kept.
        #[arg(long, value_name = "FILE", num_args = 1.., conflicts_with_all = ["channel", "seed"])]
        catch_up: Vec<PathBuf>,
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
    /// Answer one site (decision 66): sync and plan the repositories its
    /// wishes, scan and alternatives touch, with those requests for this
    /// run only, then export its catch-ups, ready for `agm sign`. Prints
    /// the settings widened, the plan, and what it could not serve or
    /// needs approval. Nothing of the input is kept.
    Answer {
        /// What the site sent: files of state and repair lines, its
        /// report, its have list.
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
        /// Destination medium or directory.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Most bytes per volume, such as 4GB or 700MiB.
        #[arg(long, value_name = "SIZE", value_parser = agm_online::config::parse_size)]
        volume_size: Option<u64>,
        /// The transfer medium, as for `agm export`.
        #[arg(long, value_name = "PROFILE", value_parser = parse_media)]
        media: Option<agm_export::media::Media>,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
        /// Extra PEM root certificates to trust, for example a proxy's.
        #[arg(long, value_name = "PATH")]
        ca_file: Option<PathBuf>,
        /// Connect to this address for every host (tests).
        #[arg(long, value_name = "ADDR")]
        connect_to: Option<std::net::SocketAddr>,
    },
    /// On a fetch host (protocol §9.5): sync, recording every request, plan,
    /// and write candidate-<id>/ for the sign hosts, with the transitions
    /// a channel release or a seed would carry. Records no transition and
    /// no release: a sign host rebuilds, checks and exports.
    Candidate {
        /// Channel whose release the candidate proposes.
        #[arg(long, conflicts_with = "seed", required_unless_present = "seed")]
        channel: Option<String>,
        /// Propose a seed instead.
        #[arg(long)]
        seed: bool,
        /// Directory in which candidate-<id>/ is made.
        #[arg(long, value_name = "DIR")]
        to: PathBuf,
        /// Reference time, RFC 3339 UTC; now when absent. The sign host's
        /// operator confirms it (decision 72).
        #[arg(long, value_name = "TIME")]
        reference_time: Option<String>,
        /// Online directory that holds agm.toml.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
        /// Extra PEM root certificates to trust, for example a proxy's.
        #[arg(long, value_name = "PATH")]
        ca_file: Option<PathBuf>,
        /// Connect to this address for every host (tests).
        #[arg(long, value_name = "ADDR")]
        connect_to: Option<std::net::SocketAddr>,
    },
    /// On a sign host (protocol §9.5 steps 1–4): rebuild a fetch host's
    /// candidate from this host's own configuration and state, and refuse
    /// it on any difference. A refused candidate leaves the state as it
    /// was; an accepted one leaves the rebuild, to export and sign.
    CheckCandidate {
        /// The candidate-<id> directory.
        #[arg(value_name = "CANDIDATE-DIR")]
        candidate: PathBuf,
        /// The reference time, RFC 3339 UTC, which must be the
        /// candidate's: the operator confirms it (decision 72).
        #[arg(long, value_name = "TIME")]
        at: String,
        /// Write the volumes of an accepted candidate here (step 5), as
        /// `agm export` would, for `agm sign`.
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
        /// Most bytes per volume, with --to, as for `agm export`.
        #[arg(long, value_name = "SIZE", value_parser = agm_online::config::parse_size, requires = "to")]
        volume_size: Option<u64>,
        /// The transfer medium, with --to, as for `agm export`.
        #[arg(long, value_name = "PROFILE", value_parser = parse_media, requires = "to")]
        media: Option<agm_export::media::Media>,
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
        /// x86_64-linux=target/x86_64-unknown-linux-musl/release/agm;
        /// repeatable. This agm when absent.
        #[arg(long = "binary", value_name = "PLATFORM=PATH")]
        binaries: Vec<String>,
    },
    /// Make and sign trust statements, which every later volume carries.
    #[command(subcommand)]
    Statement(StatementCommands),
    /// Read the online configuration, agm.toml.
    #[command(subcommand)]
    Config(ConfigCommands),
    /// Print online state the store keeps, for an operator.
    #[command(subcommand)]
    Debug(DebugCommands),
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
        /// On a sign host (protocol §9.5 step 6): rebuild this
        /// candidate-<id> directory first, and co-sign only if the volumes
        /// are that rebuild. This host then records them as its own.
        #[arg(long, value_name = "CANDIDATE-DIR", requires = "reference_time")]
        candidate: Option<PathBuf>,
        /// The candidate's reference time, which the operator confirms
        /// (decision 72).
        #[arg(long, value_name = "TIME", requires = "candidate")]
        reference_time: Option<String>,
        /// Online directory that holds agm.toml, with --candidate.
        #[arg(long, value_name = "DIR", default_value = agm_online::config::DEFAULT_ONLINE)]
        online: PathBuf,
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

/// Debug subcommands: online state the store keeps, as text.
#[derive(Subcommand)]
enum DebugCommands {
    /// Print the fetch index of an upstream, or of an `http` repository,
    /// as CJSON lines in URL order (DESIGN §3.5).
    FetchIndex {
        /// The upstream, or the `http` repository.
        #[arg(value_name = "UPSTREAM")]
        upstream: String,
        /// Online directory.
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
        /// The largest volume.json read, such as 4GiB: a larger one is
        /// refused unread, as a parse-error (protocol §6.1).
        #[arg(long, value_name = "SIZE", default_value = "4GiB", value_parser = agm_online::config::parse_size)]
        max_manifest: u64,
    },
    /// Show the offline store state.
    Status {
        /// Repositories to show; all without.
        #[arg(value_name = "REPOSITORY")]
        repositories: Vec<String>,
        /// Print only the repair lines asking to retry the holes, or to
        /// find alternatives for what needs them (protocol §4.2.2): one
        /// per transition that left holes, to copy onto paper. With
        /// --report, the list the holes go in.
        #[arg(long, value_name = "REQUEST", value_parser = ["retry", "alternatives"])]
        repairs: Option<String>,
        /// Write the report about the REPOSITORYs to FILE (protocol
        /// §4.3): their snapshots, imports, staged volumes, held roots,
        /// holes (with --repairs), wishlist and the --scan.
        #[arg(long, value_name = "FILE", requires = "repositories")]
        report: Option<PathBuf>,
        /// With --report, for recovery (protocol §4.4): write the have
        /// list of the one REPOSITORY to FILE, and its summary and kept
        /// roots into the report. Both go online together.
        #[arg(long, value_name = "FILE", requires = "report")]
        have: Option<PathBuf>,
        /// Show FILE, a report or paper lines (state and repair lines),
        /// in readable form, each repaired file with its paths, for
        /// approval before it leaves (protocol §11.1).
        #[arg(long, value_name = "FILE", conflicts_with_all = ["repositories", "repairs", "report", "have", "scan"])]
        review: Option<PathBuf>,
        /// Print what the projects below each DIR pin (Cargo.lock,
        /// uv.lock, requirements*.txt, rust-toolchain.toml,
        /// .python-version), keeping only public names (protocol §11.2).
        #[arg(long, value_name = "DIR", num_args = 1..)]
        scan: Vec<PathBuf>,
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
    },
    /// List holes in the offline store.
    Holes {
        /// Repository to list holes for.
        #[arg(value_name = "REPOSITORY")]
        repository: Option<String>,
        /// List what the holes break (protocol §7.1.1): for an apt
        /// repository, the packages removed and every package that needs
        /// one; for rustup, the toolchains, components, targets and
        /// installers concerned.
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
        link: LinkArg,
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
    /// Serve the offline store over HTTPS, and its setup page and apt
    /// repositories over plain HTTP too.
    Serve {
        /// Offline store directory.
        #[arg(long, value_name = "DIR", default_value = DEFAULT_STORE)]
        store: PathBuf,
        /// Address and port to listen on.
        #[arg(long, value_name = "ADDR", default_value = "0.0.0.0:443")]
        listen: std::net::SocketAddr,
        /// Address and port for plain HTTP: the setup page on every served
        /// name and `/` on other names, and the apt repositories' hosts
        /// (apt's default sources are http://).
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
        /// The same for plain HTTP: the setup page for names not served,
        /// and the apt hosts' content too.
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
            dry_run: true,
            online,
            ..
        } => run_dry_run(online, None),
        OnlineSubcommands::Plan {
            explain: Some(package),
            online,
            ..
        } => run_dry_run(online, Some(package)),
        OnlineSubcommands::Plan {
            reference_time,
            online,
            ..
        } => run_plan(online, reference_time.as_deref()),
        OnlineSubcommands::Export {
            channel,
            seed: _,
            catch_up,
            to,
            volume_size,
            media,
            reference_time,
            online,
        } => {
            let kind = match (channel, catch_up) {
                (Some(name), _) => agm_online::release::ExportKind::Channel(name.clone()),
                (None, files) if !files.is_empty() => match read_feedback(files, online) {
                    Ok(input) => agm_online::release::ExportKind::CatchUp(input),
                    Err(error) => return fail(&error),
                },
                (None, _) => agm_online::release::ExportKind::Seed,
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
        OnlineSubcommands::Answer {
            files,
            to,
            volume_size,
            media,
            online,
            ca_file,
            connect_to,
        } => run_answer(
            files,
            online,
            (to, volume_size.unwrap_or(0), *media),
            (ca_file.as_deref(), *connect_to),
        ),
        OnlineSubcommands::Candidate { .. } => run_candidate(commands),
        OnlineSubcommands::CheckCandidate { .. } => run_check_candidate(commands),
        OnlineSubcommands::Sign { volumes, key, at } => run_sign(volumes, key, at, (false, None)),
        OnlineSubcommands::Cosign {
            volumes,
            key,
            at,
            candidate,
            reference_time,
            online,
        } => run_sign(
            volumes,
            key,
            at,
            (
                true,
                candidate
                    .as_deref()
                    .zip(reference_time.as_deref())
                    .map(|(candidate, time)| (online.as_path(), candidate, time)),
            ),
        ),
        OnlineSubcommands::Statement(command) => run_statement(command),
        OnlineSubcommands::Config(ConfigCommands::Show { online }) => run_config_show(online),
        OnlineSubcommands::Debug(DebugCommands::FetchIndex { upstream, online }) => {
            run_debug_fetch_index(online, upstream)
        }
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
            max_manifest,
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
                *pending_retention,
                *max_manifest,
                *once,
            ),
            [] => run_drop_pending(store),
            _ => run_import(
                volumes,
                store,
                !no_verify,
                *pending_retention,
                *max_manifest,
                expect_digest.as_deref(),
            ),
        },
        status @ OfflineSubcommands::Status { .. } => run_status_command(status),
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
        } => match static_tree::write(store, to, (*link).into(), *keep) {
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
        Err(error) => fail(&error),
    }
}

/// Copy a volume to another medium, check the copy and print its figures.
fn run_copy(volume_dir: &Path, medium_dir: &Path) -> ExitCode {
    match copy::run(volume_dir, medium_dir) {
        Ok(report) => finish(write_stdout(&report.summary())),
        Err(error) => fail(&error),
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
    pending_retention: jiff::SignedDuration,
    max_manifest: u64,
    once: bool,
) -> ExitCode {
    let pause = interval.unsigned_abs();
    loop {
        match watch::pass(
            landing,
            store_dir,
            settle,
            pending_retention,
            max_manifest,
            jiff::Timestamp::now(),
        ) {
            Ok(pass) => {
                for (name, event) in pass.events {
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
                if let Some(ended) = &pass.ended {
                    print_ended(ended);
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
    max_manifest: u64,
    expect_digest: Option<&str>,
) -> ExitCode {
    let run = match import::run_all(
        paths,
        store_dir,
        verify,
        pending_retention,
        expect_digest,
        max_manifest,
        jiff::Timestamp::now(),
    ) {
        Ok(run) => run,
        Err(error) => return fail(&error),
    };
    // Each volume in turn; one that failed does not hide the others.
    let several = run.volumes.len() > 1;
    let mut status = ExitCode::SUCCESS;
    for (volume_dir, imported) in &run.volumes {
        if several && !write_stdout(&volume_dir.display().to_string()) {
            return ExitCode::FAILURE;
        }
        let printed = match imported {
            Ok(report) => print_import(report),
            Err(error) => {
                write_stderr(&error.to_string());
                false
            }
        };
        if !printed {
            status = ExitCode::FAILURE;
        }
    }
    let ended = match &run.ended {
        Ok(ended) => ended,
        Err(error) => return fail(error),
    };
    if print_ended(ended) {
        status
    } else {
        ExitCode::FAILURE
    }
}

/// Report the end of an import run on stderr: the staged volumes dropped
/// and what the collection removed; `false` when the store is damaged, so
/// nothing was removed (protocol §6.3 step 8, §7.4).
fn print_ended(ended: &import::Ended) -> bool {
    if ended.pruned.volumes > 0 {
        write_stderr(&format!(
            "dropped {} staged volumes older than the pending retention",
            ended.pruned.volumes
        ));
    }
    match &ended.collected {
        Some(report) if report.damaged => {
            write_stderr("warning: the store is damaged, nothing was removed");
            false
        }
        Some(report) if report.removed > 0 => {
            write_stderr(&format!(
                "removed {} blobs ({} bytes) no kept snapshot needs",
                report.removed, report.bytes_freed
            ));
            true
        }
        _ => true,
    }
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

/// Print one line per repository, or only `repository` when it is given,
/// each with its apt suites; an expired suite's warning goes to stderr.
/// `agm status --scan`: the entries on stdout, the notes and how many
/// were left out on stderr.
fn run_scan(dirs: &[PathBuf], store_dir: &Path) -> ExitCode {
    match agm_site::scan::run(store_dir, dirs) {
        Ok(scanned) => {
            for line in agm_site::scan::lines(&scanned.scan) {
                writeln!(io::stdout(), "{line}").ok();
            }
            for note in &scanned.notes {
                write_stderr(&format!("note: {note}"));
            }
            if scanned.left_out > 0 {
                write_stderr(&format!(
                    "left out {} entries: not public, not allowed or redacted",
                    scanned.left_out
                ));
            }
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

/// `agm status --repairs`: the repair lines, and a warning when they do
/// not fit on paper.
fn run_repairs(repository: Option<&str>, request: &str, store_dir: &Path) -> ExitCode {
    match state::repairs(store_dir, repository, repair_request(request)) {
        Ok((lines, too_many)) => {
            for line in &lines {
                writeln!(io::stdout(), "{line}").ok();
            }
            if let Some(warning) = too_many {
                write_stderr(&format!("warning: {warning}"));
            }
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

/// `agm status`, in its forms: `--report`, `--scan`, `--repairs`, plain.
fn run_status_command(command: &OfflineSubcommands) -> ExitCode {
    let OfflineSubcommands::Status {
        repositories,
        repairs,
        report,
        have,
        review,
        scan,
        store,
    } = command
    else {
        unreachable!("only a status command is passed");
    };
    if let Some(file) = review {
        return match agm_site::review::review(store, file) {
            Ok(lines) => finish(lines.iter().all(|line| write_stdout(line))),
            Err(error) => fail(&error),
        };
    }
    match (report, repairs) {
        (Some(file), _) => {
            let request = agm_site::report::Request {
                repositories: repositories.clone(),
                repairs: repairs.as_deref().map(repair_request),
                scan: scan.clone(),
                created: jiff::Timestamp::now(),
                have: have.is_some(),
            };
            run_report(&request, file, have.as_deref(), store)
        }
        (None, Some(_)) if !scan.is_empty() => {
            fail(&"--repairs and --scan go together only with --report")
        }
        (None, _) if !scan.is_empty() => run_scan(scan, store),
        (None, _) => run_status(repositories, repairs.as_deref(), store),
    }
}

/// The repair request `--repairs` names.
fn repair_request(request: &str) -> agm_core::lines::Request {
    if request == "retry" {
        agm_core::lines::Request::Retry
    } else {
        agm_core::lines::Request::Alternatives
    }
}

/// `agm status --report`: write the report, and say on stderr what it left
/// out.
fn run_report(
    request: &agm_site::report::Request,
    file: &Path,
    have: Option<&Path>,
    store_dir: &Path,
) -> ExitCode {
    match agm_site::report::write(store_dir, file, have, request) {
        Ok(built) => {
            for note in &built.notes {
                write_stderr(&format!("note: {note}"));
            }
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

fn run_status(repositories: &[String], repairs: Option<&str>, store_dir: &Path) -> ExitCode {
    let selected: Vec<Option<&str>> = if repositories.is_empty() {
        vec![None]
    } else {
        repositories.iter().map(|id| Some(id.as_str())).collect()
    };
    for repository in selected {
        let status = match repairs {
            Some(request) => run_repairs(repository, request, store_dir),
            None => print_status(repository, store_dir),
        };
        if status != ExitCode::SUCCESS {
            return status;
        }
    }
    ExitCode::SUCCESS
}

/// The status of `repository`, or of every one.
fn print_status(repository: Option<&str>, store_dir: &Path) -> ExitCode {
    let lines = match state::status(store_dir, repository, jiff::Timestamp::now()) {
        Ok(lines) => lines,
        Err(error) => return fail(&error),
    };
    for line in &lines {
        if line.starts_with("warning: ") {
            write_stderr(line);
        } else if !write_stdout(line) {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Make `root` live for `repository` and print it.
fn run_activate(repository: &str, root: &str, store_dir: &Path) -> ExitCode {
    match state::activate(store_dir, repository, root) {
        Ok(root) => finish(write_stdout(&root.to_hex())),
        Err(error) => fail(&error),
    }
}

/// Print one line per hole in `repository`, or in every repository of the
/// store; with `affected`, what the holes of `repository` break.
fn run_holes(repository: Option<&str>, affected: bool, store_dir: &Path) -> ExitCode {
    let lines = match (affected, repository) {
        (true, Some(repository)) => agm_site::holes::affected_lines(store_dir, repository),
        _ => state::holes(store_dir, repository),
    };
    match lines {
        Ok(lines) => print_lines(&lines),
        Err(error) => fail(&error),
    }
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
    match trust::add(store_dir, path, label, at, groups) {
        Ok(fingerprint) => finish(write_stdout(&fingerprint)),
        Err(error) => fail(&error),
    }
}

/// Install the verification policy in `path`, after checking it.
fn run_trust_set_policy(path: &Path, store_dir: &Path) -> ExitCode {
    match trust::set_policy(store_dir, path) {
        Ok(set) => {
            for group in &set.empty_groups {
                write_stderr(&format!("warning: no signer is in the group {group:?} yet"));
            }
            finish(write_stdout(&set.text))
        }
        Err(error) => fail(&error),
    }
}

/// Print every signer of the trust store, the groups, the policy and the
/// epoch.
fn run_trust_list(store_dir: &Path) -> ExitCode {
    match trust::list(store_dir) {
        Ok(lines) => print_lines(&lines),
        Err(error) => fail(&error),
    }
}

/// Revoke a signer of the trust store and print its fingerprint.
fn run_trust_revoke(fingerprint: &str, at: &str, store_dir: &Path) -> ExitCode {
    match trust::revoke(store_dir, fingerprint, at) {
        Ok(()) => finish(write_stdout(fingerprint)),
        Err(error) => fail(&error),
    }
}

/// Create the empty state of `repository` (protocol §4.1, §6.3).
fn run_subscribe(repository: &str, store_dir: &Path) -> ExitCode {
    match state::subscribe(store_dir, repository) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&error),
    }
}

/// Delete the state document of `repository` and print it.
fn run_unsubscribe(repository: &str, store_dir: &Path) -> ExitCode {
    match state::unsubscribe(store_dir, repository) {
        Ok(()) => finish(write_stdout(repository)),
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
        bootstrap::write(to, &key, &binaries).map_err(|error| error.to_string())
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

/// Sign each volume's `volume.json`, replacing `volume.json.sig`, or with
/// `cosign` append to it: the existing file must hold a signature, and none
/// by this key. Stops at the first volume that fails.
/// `agm sign`, or with `cosign` `agm cosign`; a co-signer given a
/// candidate (online directory, candidate directory, reference time)
/// rebuilds it and co-signs only volumes that are its rebuild (J5).
fn run_sign(
    paths: &[PathBuf],
    key: &Path,
    at: &str,
    (cosign, against): (bool, Option<(&Path, &Path, &str)>),
) -> ExitCode {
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
    let volumes = match volume::dirs(paths) {
        Ok(volumes) => volumes,
        Err(error) => return fail(&error),
    };
    if let Some((online, candidate, time)) = against {
        let checked = reference_time(Some(time)).and_then(|time| {
            message(agm_online::dir::Online::open(online).and_then(|online| {
                agm_online::check::check_and_compare(&online, candidate, &time, &volumes)
            }))
        });
        match checked {
            Ok(checked) => {
                if !write_stdout(&format!(
                    "rebuilt: the volumes are this host's rebuild of {} transitions, at {}",
                    checked.candidate.transitions.len(),
                    checked.candidate.at
                )) {
                    return ExitCode::FAILURE;
                }
            }
            Err(error) => return fail(&error),
        }
    }
    for volume_dir in &volumes {
        let printed = match volume::sign(volume_dir, &key, cosign) {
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

fn run_debug_fetch_index(dir: &Path, upstream: &str) -> ExitCode {
    let result = agm_online::dir::Online::open(dir).and_then(|online| {
        let mut out = io::BufWriter::new(io::stdout().lock());
        online
            .fetch_index(upstream)
            .write_lines(&mut out)
            .map_err(agm_online::Error::from)
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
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

fn run_dry_run(dir: &Path, package: Option<&str>) -> ExitCode {
    let result = message(
        agm_online::dir::Online::open(dir)
            .and_then(|online| agm_online::release::dry_run(&online, package)),
    );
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

/// What a site sent, from `files`, each read with a bound (protocol §4.2,
/// §4.4), and what the operator should look at in it on stderr.
fn read_feedback(files: &[PathBuf], online: &Path) -> Result<agm_online::catch_up::Input, String> {
    let mut read = Vec::new();
    for file in files {
        let bytes = agm_core::fsio::read_bounded(
            file,
            agm_online::catch_up::MAX_INPUT.max(agm_online::recovery::MAX_HAVE),
        )
        .map_err(|error| format!("reading {}: {error}", file.display()))?;
        read.push((file.display().to_string(), bytes));
    }
    let input = agm_online::catch_up::parse_files(&read).map_err(|error| error.to_string())?;
    let retries = input
        .report
        .as_ref()
        .is_some_and(|report| !report.retry.is_empty());
    if !input.repairs.is_empty() || retries {
        let online = agm_online::dir::Online::open(online).map_err(|error| error.to_string())?;
        for warning in
            agm_online::catch_up::warnings(&online, &input).map_err(|error| error.to_string())?
        {
            write_stderr(&format!("warning: {warning}"));
        }
    }
    Ok(input)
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
            print_volumes(&volumes);
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

/// `agm candidate` (protocol §9.5): the sync's failures and notes, the
/// plan, the proposed transitions and the directory. Fails when a part of
/// the sync failed, after writing the candidate: a sign host replays the
/// same failures.
fn run_candidate(command: &OnlineSubcommands) -> ExitCode {
    let OnlineSubcommands::Candidate {
        channel,
        seed: _,
        to,
        reference_time: given,
        online: dir,
        ca_file,
        connect_to,
    } = command
    else {
        unreachable!("run_candidate takes `agm candidate`")
    };
    let export = channel.clone().map_or(
        agm_online::candidate::Export::Seed,
        agm_online::candidate::Export::Channel,
    );
    let (export, ca_file) = (&export, ca_file.as_deref());
    let result = reference_time(given.as_deref()).and_then(|time| {
        let online = message(agm_online::dir::Online::open(dir))?;
        let engine = fetch_engine(ca_file, *connect_to)?;
        message(agm_online::candidate::write(
            &online, export, &time, &engine, to,
        ))
    });
    match result {
        Ok(written) => {
            for failure in &written.report.failed {
                writeln!(io::stderr(), "agm: {failure}").ok();
            }
            let mut out = io::stdout().lock();
            for line in written.report.notes.iter().chain(&written.plan) {
                writeln!(out, "{line}").ok();
            }
            for proposed in &written.candidate.transitions {
                writeln!(
                    out,
                    "proposed {} -> {}",
                    proposed.repository, proposed.result.seq
                )
                .ok();
            }
            writeln!(
                out,
                "{}: {} requests, {} blobs, {} bytes, at {}",
                written.path.display(),
                written.candidate.record.requests().len(),
                written.blobs.0,
                written.blobs.1,
                written.candidate.at
            )
            .ok();
            if written.report.failed.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => fail(&error),
    }
}

/// `agm check-candidate` (protocol §9.5): the replay's failures, which
/// the fetch host had too, the plan, and the verdict.
fn run_check_candidate(command: &OnlineSubcommands) -> ExitCode {
    let OnlineSubcommands::CheckCandidate {
        candidate,
        at,
        to,
        volume_size,
        media,
        online: dir,
    } = command
    else {
        unreachable!("run_check_candidate takes `agm check-candidate`")
    };
    let result = reference_time(Some(at)).and_then(|time| {
        message(agm_online::dir::Online::open(dir).and_then(|online| {
            match to {
                Some(to) => agm_online::check::check_and_export(
                    &online,
                    candidate,
                    &time,
                    (to, volume_size.unwrap_or(0), *media),
                )
                .map(|(checked, volumes)| (checked, Some(volumes))),
                None => agm_online::check::check(&online, candidate, &time)
                    .map(|checked| (checked, None)),
            }
        }))
    });
    match result {
        Ok((checked, volumes)) => {
            for failure in &checked.report.failed {
                writeln!(io::stderr(), "agm: {failure} (as on the fetch host)").ok();
            }
            let mut out = io::stdout().lock();
            for line in &checked.plan {
                writeln!(out, "{line}").ok();
            }
            writeln!(
                out,
                "accepted: {} transitions, {} requests, {} blobs, at {}",
                checked.candidate.transitions.len(),
                checked.candidate.record.requests().len(),
                checked.blobs,
                checked.candidate.at
            )
            .ok();
            drop(out);
            if let Some(volumes) = volumes {
                print_volumes(&volumes);
            }
            ExitCode::SUCCESS
        }
        Err(error) => fail(&error),
    }
}

/// `agm answer` (decision 66): the answer's lines, then its volumes. Fails
/// when a part of the sync failed, after writing what it could.
fn run_answer(
    files: &[PathBuf],
    dir: &Path,
    (to, volume_size, media): (&Path, u64, Option<agm_export::media::Media>),
    (ca_file, connect_to): (Option<&Path>, Option<std::net::SocketAddr>),
) -> ExitCode {
    let result = read_feedback(files, dir).and_then(|input| {
        let mut online = message(agm_online::dir::Online::open(dir))?;
        let engine = fetch_engine(ca_file, connect_to)?;
        message(agm_online::answer::answer(
            &mut online,
            input,
            &engine,
            jiff::Timestamp::now(),
            to,
            volume_size,
            media,
        ))
    });
    let answered = match result {
        Ok(answered) => answered,
        Err(error) => return fail(&error),
    };
    for line in answered.pinned.iter().chain(&answered.widened) {
        write_stdout(&format!("for this run: {line}"));
    }
    let mut failed = false;
    if let Some(report) = &answered.sync {
        for failure in &report.failed {
            write_stderr(&format!("agm: {failure}"));
        }
        for note in &report.notes {
            write_stdout(note);
        }
        failed = !report.failed.is_empty();
    }
    for line in &answered.planned {
        write_stdout(line);
    }
    print_volumes(&answered.volumes);
    for line in &answered.unserved {
        write_stdout(&format!("for the operator: {line}"));
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// What each volume holds, where it is, and the next step.
fn print_volumes(volumes: &[agm_export::BuiltVolume]) {
    for built in volumes {
        for transition in &built.manifest.transitions {
            let what = if transition.is_carry() {
                "carry for"
            } else {
                "to"
            };
            write_stdout(&format!(
                "{} {what} #{}: {} files",
                transition.repository,
                transition.result.seq,
                transition.files.len()
            ));
        }
        write_stdout(&format!("wrote {}", built.path.display()));
    }
    write_stdout("sign each volume with `agm sign`");
}

#[allow(clippy::missing_panics_doc, reason = "tests assert, which fail loudly")]
#[cfg(test)]
mod tests {
    /// `agm sign`, or `agm cosign` with no candidate.
    fn sign_plain(paths: &[PathBuf], key: &Path, at: &str, cosign: bool) -> ExitCode {
        run_sign(paths, key, at, (cosign, None))
    }

    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;

    use agm_archive::options::ArchiveFormat;
    use agm_archive::writer::ArchiveWriter;
    use agm_core::naming::{self, Category};
    use agm_core::root::{Kind, Root};
    use agm_core::tree::{Entry, Node};
    use agm_core::volume::{Base, File, FileKind, Transition};
    use agm_export::{BlobSource, VolumePlan, WriteOptions, write_volume};

    use agm_core::store::Hash;
    use agm_import::ImportStore;
    use agm_import::import::STATE_DIR;
    use agm_sign::TrustedKey;
    use agm_site::{SIGNATURE_FILE, TRUST_FILE, VOLUME_FILE};

    use super::*;

    /// The signer lines of `agm trust list`: `<fingerprint> <label>
    /// revoked|ok`.
    fn trust_lines(store_dir: &Path) -> Vec<String> {
        trust::list(store_dir)
            .expect("list the trust store")
            .into_iter()
            .filter(|line| {
                !["group ", "policy ", "epoch ", "waiting: "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .collect()
    }

    const ADDED_AT: &str = "2026-12-10T00:00:00Z";
    const REVOKED_AT: &str = "2026-12-11T00:00:00Z";
    const FIXTURE_BUNDLE: &str = "20261208T1947Z-3f2a9c1e";
    const FIXTURE_CREATED: &str = "2026-12-08T19:47:50Z";
    const FIXTURE_REPOSITORY: &str = "crates-top5000";

    /// A temporary store or volume directory of the test, cleaned first
    /// and not made, removed with the guard.
    fn temp_dir(name: &str) -> agm_testutil::TestDir {
        agm_testutil::TestDir::unmade(&format!("cli-{name}"))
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
    fn parses_candidate_with_a_channel_or_a_seed() {
        assert!(matches!(
            Cli::try_parse_from(["agm", "candidate", "--channel", "weekly", "--to", "x"]),
            Ok(Cli {
                online: OnlineCommands {
                    command: Some(OnlineSubcommands::Candidate {
                        channel: Some(channel),
                        seed: false,
                        ..
                    }),
                },
                ..
            }) if channel == "weekly"
        ));
        assert!(Cli::try_parse_from(["agm", "candidate", "--seed", "--to", "x"]).is_ok());
        for refused in [
            vec!["agm", "candidate", "--to", "x"],
            vec![
                "agm",
                "candidate",
                "--seed",
                "--channel",
                "weekly",
                "--to",
                "x",
            ],
            vec!["agm", "candidate", "--seed"],
        ] {
            assert!(Cli::try_parse_from(&refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn parses_check_candidate_with_its_time() {
        assert!(matches!(
            Cli::try_parse_from([
                "agm",
                "check-candidate",
                "c",
                "--at",
                "2027-01-01T00:00:00Z"
            ]),
            Ok(Cli {
                online: OnlineCommands {
                    command: Some(OnlineSubcommands::CheckCandidate { .. }),
                },
                ..
            })
        ));
        assert!(Cli::try_parse_from(["agm", "check-candidate", "c"]).is_err());
        let at = "2027-01-01T00:00:00Z";
        assert!(
            Cli::try_parse_from(["agm", "check-candidate", "c", "--at", at, "--to", "m"]).is_ok()
        );
        // The volume options need --to.
        assert!(
            Cli::try_parse_from([
                "agm",
                "check-candidate",
                "c",
                "--at",
                at,
                "--media",
                "exfat"
            ])
            .is_err()
        );
        let cosign = ["agm", "cosign", "v", "--key", "k", "--at", at];
        assert!(matches!(
            Cli::try_parse_from(
                cosign
                    .iter()
                    .chain(&["--candidate", "c", "--reference-time", at])
            ),
            Ok(Cli {
                online: OnlineCommands {
                    command: Some(OnlineSubcommands::Cosign {
                        candidate: Some(_),
                        reference_time: Some(_),
                        ..
                    }),
                },
                ..
            })
        ));
        // A candidate needs its reference time, and the time its candidate.
        assert!(Cli::try_parse_from(cosign.iter().chain(&["--candidate", "c"])).is_err());
        assert!(Cli::try_parse_from(cosign.iter().chain(&["--reference-time", at])).is_err());
    }

    #[test]
    fn parses_export_catch_up_alone() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "export", "--catch-up", "lines.txt", "--to", "x"]),
                Ok(Cli {
                    online: OnlineCommands {
                        command: Some(OnlineSubcommands::Export {
                            channel: None,
                            seed: false,
                            catch_up: files,
                            ..
                        }),
                    },
                    ..
                }) if files == [Path::new("lines.txt")]
            ),
            "`agm export --catch-up lines.txt --to x` should parse"
        );
        for other in [["--seed", ""], ["--channel", "weekly"]] {
            let mut args = vec!["agm", "export", "--catch-up", "lines.txt", "--to", "x"];
            args.extend(other.iter().filter(|arg| !arg.is_empty()));
            assert!(Cli::try_parse_from(args).is_err(), "{other:?}");
        }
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
    fn parses_status_repairs_with_a_request() {
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "status", "--repairs", "retry"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status {
                            repairs: Some(request),
                            ..
                        }),
                    },
                    ..
                }) if request == "retry"
            ),
            "`agm status --repairs retry` should parse"
        );
        assert!(Cli::try_parse_from(["agm", "status", "--repairs", "again"]).is_err());
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "status", "--scan", "/src/a", "/src/b"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status { scan, .. }),
                    },
                    ..
                }) if scan.len() == 2
            ),
            "`agm status --scan DIR DIR` should parse"
        );
        assert!(
            matches!(
                Cli::try_parse_from([
                    "agm", "status", "--report", "r.json", "crates", "pypi", "--repairs", "retry",
                    "--scan", "/src",
                ]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status {
                            repositories,
                            repairs: Some(request),
                            report: Some(file),
                            scan,
                            ..
                        }),
                    },
                    ..
                }) if repositories == ["crates", "pypi"]
                    && request == "retry"
                    && file == std::path::Path::new("r.json")
                    && scan.len() == 1
            ),
            "`agm status --report FILE REPOSITORY... --repairs retry --scan DIR` should parse"
        );
        assert!(
            Cli::try_parse_from(["agm", "status", "--report", "r.json"]).is_err(),
            "a report names its repositories"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "status", "--review", "lines.txt"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status { review: Some(file), .. }),
                    },
                    ..
                }) if file == std::path::Path::new("lines.txt")
            ),
            "`agm status --review FILE` should parse"
        );
        assert!(
            Cli::try_parse_from(["agm", "status", "--review", "r.json", "--repairs", "retry"])
                .is_err()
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
                            repositories,
                            repairs: None,
                            store,
                            ..
                        }),
                    },
                    ..
                }) if repositories.is_empty() && store == std::path::Path::new("/srv/agm")
            ),
            "`agm status --store /srv/agm` should parse"
        );
        assert!(
            matches!(
                Cli::try_parse_from(["agm", "status", "pypi", "--store", "/srv/agm"]),
                Ok(Cli {
                    offline: OfflineCommands {
                        command: Some(OfflineSubcommands::Status {
                            repositories,
                            repairs: None,
                            store,
                            ..
                        }),
                    },
                    ..
                }) if repositories == ["pypi"] && store == std::path::Path::new("/srv/agm")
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
        assert_eq!(
            state::holes(&root, None).expect("no holes"),
            Vec::<String>::new()
        );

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
        assert_eq!(state::holes(&root, None).expect("holes"), expected);
        assert_eq!(state::holes(&root, Some("pypi")).expect("holes"), expected);
        // A named repository without a state is an error.
        assert!(state::holes(&root, Some("cargo")).is_err());

        assert_eq!(run_holes(None, false, &root), ExitCode::SUCCESS);
        assert_eq!(run_holes(Some("pypi"), false, &root), ExitCode::SUCCESS);
        assert_eq!(run_holes(Some("cargo"), false, &root), ExitCode::FAILURE);
        // `--affected` of a repository with no live snapshot fails.
        assert_eq!(run_holes(Some("pypi"), true, &root), ExitCode::FAILURE);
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
        let (read, policy) = trust::read_policy(&root).expect("read");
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
        assert_eq!(
            trust::read_policy(&root).expect("read").1.accept[0]
                .all
                .len(),
            2
        );
        // An invalid policy and an invalid group name change nothing.
        fs::write(&file, r#"{"agm":"trust-policy/1","accept":[]}"#).expect("write");
        assert_eq!(run_trust_set_policy(&file, &root), ExitCode::FAILURE);
        assert_eq!(
            trust::read_policy(&root).expect("read").1.accept[0]
                .all
                .len(),
            2
        );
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
        assert_eq!(
            trust::read_trust(&root).expect("read").fingerprints().len(),
            1
        );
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
        assert_eq!(trust_lines(&root), Vec::<String>::new());

        assert_eq!(
            run_trust_add(&certificate_path, "bootstrap", ADDED_AT, &[], &root),
            ExitCode::SUCCESS
        );
        let trust = trust::read_trust(&root).expect("read the trust store");
        let fingerprint = key.fingerprint();
        assert_eq!(trust.fingerprints(), vec![fingerprint.as_str()]);
        let entry = trust.get(&fingerprint).expect("the added key");
        assert_eq!(entry.label, "bootstrap");
        assert_eq!(entry.added_at, ADDED_AT);
        assert_eq!(entry.revoked_at, None);
        assert_eq!(
            trust_lines(&root),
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
        assert_eq!(trust::read_trust(&root).expect("reread"), trust);

        // Revocation keeps the entry and marks it.
        assert_eq!(
            run_trust_revoke(&fingerprint, REVOKED_AT, &root),
            ExitCode::SUCCESS
        );
        let trust = trust::read_trust(&root).expect("reread the trust store");
        assert_eq!(
            trust
                .get(&fingerprint)
                .expect("the revoked key")
                .revoked_at
                .as_deref(),
            Some(REVOKED_AT)
        );
        assert_eq!(
            trust_lines(&root),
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
    }

    #[test]
    fn trust_list_rejects_a_document_that_does_not_parse() {
        let root = temp_dir("trust-broken");
        fs::create_dir_all(&root).expect("create the store directory");
        fs::write(root.join(TRUST_FILE), r#"{"agm":"trust/1"}"#).expect("write the document");
        assert!(trust::read_trust(&root).is_err());
        assert_eq!(run_trust_list(&root), ExitCode::FAILURE);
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
            sign_plain(std::slice::from_ref(&volume), &secret, ADDED_AT, false),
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
            sign_plain(std::slice::from_ref(&volume), &key_path, ADDED_AT, false),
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
            sign_plain(&[medium], &key_path, ADDED_AT, false),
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
            sign_plain(&[root.join("absent")], &key_path, ADDED_AT, false),
            ExitCode::FAILURE
        );
        assert_eq!(
            sign_plain(std::slice::from_ref(&volume), &key_path, "tomorrow", false),
            ExitCode::FAILURE
        );

        // A cosignature is appended, once per key.
        let other = SigningKey::generate("Other <cosign@example.com>").expect("generate");
        let other_path = root.join("cosigner.pgp");
        fs::write(&other_path, other.to_armored().expect("armor")).expect("write the key");
        assert_eq!(
            sign_plain(std::slice::from_ref(&volume), &key_path, ADDED_AT, true),
            ExitCode::FAILURE
        );
        assert_eq!(
            sign_plain(std::slice::from_ref(&volume), &other_path, ADDED_AT, true),
            ExitCode::SUCCESS
        );
        assert_eq!(
            sign_plain(std::slice::from_ref(&volume), &other_path, ADDED_AT, true),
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
            sign_plain(std::slice::from_ref(&volume), &other_path, ADDED_AT, true),
            ExitCode::FAILURE
        );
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
        agm_site::testing::sign(&built.path);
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
        agm_site::testing::trust(&store);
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
    }

    #[test]
    fn backup_refuses_a_non_empty_destination() {
        let store = temp_dir("backup-full-store");
        let to = temp_dir("backup-full-to");
        assert_eq!(run_subscribe(FIXTURE_REPOSITORY, &store), ExitCode::SUCCESS);
        fs::create_dir_all(&to).expect("create the destination");
        fs::write(to.join("keep.txt"), b"keep").expect("write the destination");

        let agm_site::Error::Problems(errors) =
            backup::run(&store, &to).expect_err("the destination is not empty")
        else {
            panic!("a backup fails with its problems")
        };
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

        let agm_site::Error::Problems(errors) =
            copy::run(&fixture.built.path, &medium).expect_err("the payload differs")
        else {
            panic!("a copy fails with its problems")
        };
        assert!(
            errors.iter().any(|line| line.contains(&fixture.payload)),
            "{errors:?}"
        );
    }
}
