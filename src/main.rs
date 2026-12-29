//! Command line. Only argument parsing, dispatch and output; the work is in the library (`src/lib.rs`).
//!
//! Output: a command's result (its report) goes to stdout; progress and diagnostics go to stderr through
//! the `log` facade, at `info` by default (`-v` debug, `-vv` trace, `-q` warnings only, `-qq` errors
//! only). `FAF_DELTAFORGE_LOG` takes an env_logger filter and overrides the flags, e.g. `FAF_DELTAFORGE_LOG=gate=debug` for
//! every recipe the compliance gate drops. `install --json` writes events for other programs to stdout instead. Everything printed has its control characters escaped.
use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use std::fmt::Display;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use faf_deltaforge::client::events::{ErrorKind, Event};
use faf_deltaforge::config::{self, Config};
use faf_deltaforge::legacy::release::Release;
use faf_deltaforge::legacy::Inputs;
use faf_deltaforge::publish::{GateConfig, PublishConfig, SignConfig};
use faf_deltaforge::repo::format::DEFAULT_CHANNEL;
use faf_deltaforge::repo::{sign, transport, Repo};
use faf_deltaforge::util::{hex, printable};
use faf_deltaforge::{analysis, client, legacy, publish, verify};

/// Inputs shared by most commands. Defaults are the test machine's paths; override with the flags or
/// the environment variables.
#[derive(Args, Clone)]
struct InputArgs {
    /// Directory with the legacy FAF files
    #[arg(long, env = "FAF_DELTAFORGE_LEGACY_DIR", default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
    dir: PathBuf,
    #[arg(long, default_value = "data/updates_faf_files.csv")]
    files_csv: PathBuf,
    #[arg(long, default_value = "data/updates_faf.csv")]
    logical_csv: PathBuf,
    /// Retail inventories (JSONL from scan-retail), one per edition
    #[arg(long, env = "FAF_DELTAFORGE_BASELINES", value_delimiter = ',', default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
    baseline: Vec<PathBuf>,
    /// Retail install roots, same order as --baseline
    #[arg(long, env = "FAF_DELTAFORGE_ROOTS", value_delimiter = ',', default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
    roots: Vec<PathBuf>,
    /// Extra retail sources per derived content (from `compliance`)
    #[arg(long, default_value = "out/derived_sources.csv")]
    derived: PathBuf,
    /// A version built from a source tree (fa repo checkout) instead of the legacy files:
    /// `<version>=<dir>[:<exe file>]`, repeatable. Replaces the legacy files of that version
    #[arg(long = "release", value_parser = Release::parse)]
    releases: Vec<Release>,
}

impl InputArgs {
    fn inputs(self) -> Inputs {
        Inputs { legacy_dir: self.dir, files_csv: self.files_csv, logical_csv: self.logical_csv, baselines: self.baseline, roots: self.roots, derived_csv: self.derived, releases: self.releases }
    }
}

#[derive(Args)]
struct S3Args {
    /// S3-compatible endpoint (default: $AWS_ENDPOINT_URL or AWS); credentials from AWS_ACCESS_KEY_ID /
    /// AWS_SECRET_ACCESS_KEY, anonymous without
    #[arg(long)]
    s3_endpoint: Option<String>,
    #[arg(long)]
    s3_region: Option<String>,
}

impl S3Args {
    /// Fill what the flags leave open from the config file (client commands only: the publisher's
    /// push/gc take their endpoint from flags and the environment).
    fn with_config(mut self, cfg: &Config) -> Self {
        self.s3_endpoint = self.s3_endpoint.or_else(|| cfg.s3_endpoint.clone());
        self.s3_region = self.s3_region.or_else(|| cfg.s3_region.clone());
        self
    }

    fn repo(self, spec: &str) -> Result<Repo> {
        Repo::parse(spec, &transport::Opts { s3_endpoint: self.s3_endpoint, s3_region: self.s3_region, s3_credentials: transport::Credentials::FromEnv })
    }
}

#[derive(Args)]
struct GateArgs {
    /// Max retail bytes a single overlay recipe may carry (lower-bound measurement)
    #[arg(long, default_value_t = 65536)]
    max_leak: u64,
    /// Same for an exe recipe (bsdiff anchors need a literal budget, see DESIGN-NEXT.md 3.12)
    #[arg(long, default_value_t = 1048576)]
    max_leak_exe: u64,
    /// Window sampling divisor of the gate (power of two; smaller = finer, more memory)
    #[arg(long, default_value_t = 32)]
    leak_mdiv: u64,
    /// Disable the compliance gate
    #[arg(long)]
    no_leak_gate: bool,
    /// Publish even if recipes over budget leave an edition without a usable recipe
    #[arg(long)]
    allow_leak_violations: bool,
    /// Where the gate writes its per-recipe leak list
    #[arg(long, default_value = "out/leak_gate.csv")]
    leak_report: PathBuf,
}

impl GateArgs {
    fn config(self) -> GateConfig {
        GateConfig { enabled: !self.no_leak_gate, mdiv: self.leak_mdiv, max_leak: self.max_leak, max_leak_exe: self.max_leak_exe, allow_violations: self.allow_leak_violations, report: self.leak_report }
    }
}

/// Which versions the download reports show (defaults: the real FAF history)
#[derive(Args)]
struct ReportArgs {
    /// Versions for the "fresh install of V" rows (the newest is always added)
    #[arg(long, value_delimiter = ',')]
    targets: Option<Vec<u32>>,
    /// Mean download over the last N versions
    #[arg(long, default_value_t = 40)]
    last: usize,
    /// First version of the "all versions" means and the age curve (keyframes)
    #[arg(long, default_value_t = 3626)]
    since: u32,
}

impl ReportArgs {
    fn versions(self, default_targets: &[u32]) -> analysis::ReportVersions {
        analysis::ReportVersions { targets: self.targets.unwrap_or_else(|| default_targets.to_vec()), last: self.last, since: self.since }
    }
}

#[derive(Parser)]
#[command(name = "faf-deltaforge", version, about = "Next-generation FAF patching: prototype (publish/install/verify) and measurements")]
struct Cli {
    /// More log output (-v debug, -vv trace)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Less log output (-q warnings only, -qq errors only)
    #[arg(short, long, global = true, action = clap::ArgAction::Count, conflicts_with = "verbose")]
    quiet: u8,
    /// Config file with defaults for the client commands (default: the platform config directory, see
    /// `config path`); precedence is flag > environment variable > config file > built-in default
    #[arg(long, global = true, env = config::ENV_CONFIG, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

/// Log lines to stderr: `info` plain, other levels prefixed (`warning: ...`), the target for debug and
/// trace. Dependencies log at `warn` and above unless `FAF_DELTAFORGE_LOG` says otherwise.
fn init_logging(verbose: u8, quiet: u8) {
    let level = match (verbose, quiet) {
        (0, 0) => "info",
        (1, _) => "debug",
        (v, _) if v >= 2 => "trace",
        (_, 1) => "warn",
        _ => "error",
    };
    let default = format!("warn,faf_deltaforge={level}");
    env_logger::Builder::new()
        .parse_filters(&std::env::var("FAF_DELTAFORGE_LOG").unwrap_or(default))
        .format(|buf, rec| {
            let msg = rec.args().to_string();
            let msg = printable(&msg);
            match rec.level() {
                log::Level::Info => writeln!(buf, "{msg}"),
                log::Level::Warn => writeln!(buf, "warning: {msg}"),
                log::Level::Error => writeln!(buf, "error: {msg}"),
                l => writeln!(buf, "{}: [{}] {msg}", l.as_str().to_lowercase(), rec.target()),
            }
        })
        .init();
}

/// A command's result on stdout.
fn say(x: impl Display) {
    println!("{}", printable(&x.to_string()));
}

/// One event of `install --json` on stdout. A reader that went away does not stop the install.
fn emit(e: Event) {
    let _ = writeln!(std::io::stdout(), "{}", serde_json::to_string(&e).expect("events are plain data"));
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config file's location and its settings
    Show,
    /// Print the config file's location
    Path,
    /// Set a key (validated; paths are stored absolute)
    Set { key: String, value: String },
    /// Remove a key (back to the default)
    Unset { key: String },
}

#[derive(Subcommand)]
enum Cmd {
    // ------------------------------------------------------------------ prototype
    /// Server: publish versions into a channel of a static repository (manifests + blobs + index)
    Publish {
        #[command(flatten)]
        inp: InputArgs,
        /// Repository directory to write
        #[arg(long)]
        repo: PathBuf,
        /// Channel to publish into
        #[arg(long, default_value = DEFAULT_CHANNEL)]
        channel: String,
        /// Retention: keep only this many newest versions in the channel (0 = all); run gc afterwards
        #[arg(long, default_value_t = 0)]
        keep: usize,
        /// Replace published manifests that this run computes differently (other settings, fixed
        /// inputs); by default a published manifest never changes
        #[arg(long)]
        rewrite: bool,
        /// Versions to publish, comma separated (`--release` versions are added)
        #[arg(long, value_delimiter = ',')]
        versions: Vec<u32>,
        /// zstd level
        #[arg(long, default_value_t = 10)]
        level: i32,
        #[command(flatten)]
        gate: GateArgs,
        /// Exe: retail-anchor recipes for every N-th build (0 = only the first build; 1 = every build)
        #[arg(long, default_value_t = 0)]
        exe_anchor_every: u32,
        /// Release signing key (hex file from `keygen`), delegated for the channel; without it the
        /// channel index is unsigned
        #[arg(long)]
        sign_key: Option<PathBuf>,
        /// Repository id, bound into keys.json and the channel indexes
        #[arg(long, default_value = "faf")]
        repo_id: String,
        /// Validity of index.json; the publisher has to re-sign before it expires
        #[arg(long, default_value_t = 30)]
        index_valid_days: u64,
    },
    /// Upload a local repository directory to s3://bucket/prefix (or another directory); never deletes
    Push {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        to: String,
        #[command(flatten)]
        s3: S3Args,
    },
    /// Server: remove objects no channel references (dry run unless --delete); checks completeness
    Gc {
        /// Repository: directory or s3://bucket/prefix
        #[arg(long)]
        repo: String,
        #[command(flatten)]
        s3: S3Args,
        /// Delete unreferenced objects older than the grace period (otherwise only report)
        #[arg(long)]
        delete: bool,
        /// How long an object must have been unreferenced before it is deleted (clients that fetched
        /// an older index, publishes in progress)
        #[arg(long, default_value_t = 24)]
        grace_hours: u64,
        /// Fail if a referenced object is missing or has a wrong size
        #[arg(long)]
        check: bool,
    },
    /// Client: build the tree for a version from a repository and a local retail install
    ///
    /// Settings left out are read from the config file (`config set`); see `config --help`.
    Install {
        /// Repository: directory, http(s)://host/base, or s3://bucket/prefix [config: repo]
        #[arg(long, env = "FAF_DELTAFORGE_REPO")]
        repo: Option<String>,
        #[command(flatten)]
        s3: S3Args,
        /// Trusted root public key (hex or file) [config: pubkey]
        #[arg(long, env = "FAF_DELTAFORGE_PUBKEY")]
        pubkey: Option<String>,
        /// Install without verifying signatures (development only; never taken from the config)
        #[arg(long)]
        insecure: bool,
        /// Retail install root (read only) [config: retail]
        #[arg(long, env = "FAF_DELTAFORGE_RETAIL")]
        retail: Option<PathBuf>,
        /// Work directory (retail index, content store, trees) [config: work; default: the platform data
        /// directory, e.g. ~/.local/share/faf-deltaforge]
        #[arg(long, env = "FAF_DELTAFORGE_WORK")]
        work: Option<PathBuf>,
        /// Channel [config: channel; default stable]
        #[arg(long, env = "FAF_DELTAFORGE_CHANNEL")]
        channel: Option<String>,
        /// Version to install (default: the channel's newest)
        #[arg(long)]
        version: Option<u32>,
        /// Content store limit in MB (0 = unlimited): contents no kept tree references are evicted (least
        /// recently used first); if still over, the oldest trees (never the current one) are removed
        /// [config: cache_mb; default 3072]
        #[arg(long)]
        cache_mb: Option<u64>,
        /// Keep the trees of this many most recently installed versions per channel (0 = all); pruned
        /// trees are rebuilt from the store without downloads [config: keep_trees; default 3]
        #[arg(long)]
        keep_trees: Option<usize>,
        #[arg(long)]
        rescan: bool,
        /// For programs: write progress and the result to stdout as JSON, one event per line
        #[arg(long)]
        json: bool,
    },
    /// End-to-end check of an installed tree against the legacy FAF files
    Verify {
        #[command(flatten)]
        inp: InputArgs,
        /// Retail install root [config: retail]
        #[arg(long, env = "FAF_DELTAFORGE_RETAIL")]
        retail: Option<PathBuf>,
        /// Work directory [config: work; default: the platform data directory]
        #[arg(long, env = "FAF_DELTAFORGE_WORK")]
        work: Option<PathBuf>,
        /// Channel [config: channel; default stable]
        #[arg(long, env = "FAF_DELTAFORGE_CHANNEL")]
        channel: Option<String>,
        #[arg(long)]
        version: u32,
    },
    /// First-time setup: write the config file (retail install, repository, root public key)
    ///
    /// Values come from the flags; what is missing is asked for on a terminal (the retail install is
    /// pre-filled when found in a usual Steam/GOG location). Existing settings are kept and offered as
    /// the default, so running it again is safe. Without a terminal, missing values are an error.
    Init {
        /// Retail install root (the folder with bin/SupremeCommander.exe)
        #[arg(long)]
        retail: Option<PathBuf>,
        /// Repository: http(s)://host/base, s3://bucket/prefix or a directory
        #[arg(long)]
        repo: Option<String>,
        /// Trusted root public key (hex or file)
        #[arg(long)]
        pubkey: Option<String>,
        /// Work directory (default: the platform data directory; not asked for)
        #[arg(long)]
        work: Option<PathBuf>,
    },
    /// Persisted settings: show, set, unset, path
    ///
    /// The config file holds defaults for `install` and `verify` (keys: repo, pubkey, retail, work,
    /// channel, cache_mb, keep_trees, s3_endpoint, s3_region), so a player sets them once:
    ///
    ///   faf-deltaforge config set retail "~/.steam/steam/steamapps/common/Supreme Commander Forged Alliance"
    ///   faf-deltaforge config set repo https://cdn.example/faf
    ///   faf-deltaforge config set pubkey /path/to/root.pub
    ///   faf-deltaforge install
    ///
    /// Precedence: flag > environment variable (FAF_DELTAFORGE_<KEY>) > config file > default.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Generate an Ed25519 key pair: <OUT>.key (secret) and <OUT>.pub (public)
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Root key signs keys.json: the release public keys and the channels each may sign
    Delegate {
        #[arg(long)]
        root_key: PathBuf,
        /// Release public key (hex or file), optionally with its channels: `keys/ci.pub=develop`
        /// (default: all channels); repeatable. Lists every allowed key: keys left out lose access
        #[arg(long, required = true)]
        release_pub: Vec<String>,
        #[arg(long, default_value = "faf")]
        repo_id: String,
        #[arg(long, default_value_t = 365)]
        valid_days: u64,
        /// Where to write keys.json (inside the repository directory)
        #[arg(long)]
        out: PathBuf,
    },

    // ------------------------------------------------------------------ measurements
    /// Phase 1: index every loose file and every archive entry of a retail install (JSONL)
    ScanRetail {
        root: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Phase 1: compare two inventories by content hash
    DiffRetail {
        a: PathBuf,
        b: PathBuf,
        /// Max differing entries to list
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Phase 2: integrity, per-version overlay sizes and change frequency of the FAF history
    ScanFaf {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        /// Skip the MD5 verification pass (reads all 49 GB otherwise)
        #[arg(long)]
        skip_md5: bool,
    },
    /// Phase 3: zstd patch-from sizes per distinct overlay content and download scenarios
    Simulate {
        #[command(flatten)]
        inp: InputArgs,
        #[command(flatten)]
        report: ReportArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Build overlay-only manifests per version and measure zstd full/delta sizes
    BuildManifests {
        #[command(flatten)]
        inp: InputArgs,
        /// Scratch dir for the compressed manifests
        #[arg(long, default_value = "work")]
        work: PathBuf,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Phase 3: retail content found in FAF files / patch literals; writes derived_sources.csv
    Compliance {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        /// Window sampling divisor (power of two); smaller = finer, more memory
        #[arg(long, default_value_t = 32)]
        mdiv: u64,
        /// Min leaked bytes for a file to be treated as derived
        #[arg(long, default_value_t = 1024)]
        min_cover: u64,
        /// Min hit windows for a retail file to count as a source
        #[arg(long, default_value_t = 8)]
        min_windows: usize,
    },
    /// Final compliance check against final dictionaries (same-path source + derived sources)
    FinalCheck {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 32)]
        mdiv: u64,
    },
    /// Phase 3: keyframe policies (none / 20 / 30 / 50 %): storage and download sizes
    Keyframes {
        #[command(flatten)]
        inp: InputArgs,
        #[command(flatten)]
        report: ReportArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Exe analysis: FAF exe builds vs retail exe and vs previous build (zstd, bsdiff, leaks)
    Exe {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 9)]
        level: i32,
        #[arg(long, default_value_t = 32)]
        mdiv: u64,
    },
    /// Exe leak origin: are the retail bytes missing from the client's own exe in its other files?
    ExeLeak {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 8)]
        mdiv: u64,
    },
    /// Overlay patches against the GOG baseline vs the Steam baseline
    EditionDiff {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Mount-order check: engine order (first mounted wins, whitelist) vs highest-fileId-wins
    MountCheck {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
    },
    /// Hiding question: retail entries lost because their archive is no longer mounted
    Hiding {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose, cli.quiet);
    let json = matches!(cli.cmd, Cmd::Install { json: true, .. });
    match run(cli.cmd, cli.config.as_deref()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // the chain, one cause per line; messages can carry repository text, so escape them
            let mut msg = format!("error: {e}");
            for c in e.chain().skip(1) {
                msg.push_str(&format!("\n  caused by: {c}"));
            }
            eprintln!("{}", printable(&msg));
            let kind = ErrorKind::of(&e);
            if json {
                emit(Event::Error { kind, message: format!("{e:#}") });
            }
            ExitCode::from(kind.exit_code())
        }
    }
}

fn need_retail(flag: Option<PathBuf>, cfg: &Config) -> Result<PathBuf> {
    flag.or_else(|| cfg.retail.clone()).ok_or_else(|| anyhow::anyhow!("give the retail install with --retail <dir> or `faf-deltaforge config set retail <dir>`"))
}

fn work_dir(flag: Option<PathBuf>, cfg: &Config) -> Result<PathBuf> {
    flag.or_else(|| cfg.work.clone()).or_else(config::default_work).ok_or_else(|| anyhow::anyhow!("give a work directory with --work <dir> or `faf-deltaforge config set work <dir>`"))
}

/// Ask on stderr, read a line from stdin; `None` = end of input.
fn prompt(label: &str, default: Option<&str>) -> Result<Option<String>> {
    use std::io::BufRead;
    match default {
        Some(d) => eprint!("{label} [{d}]: "),
        None => eprint!("{label}: "),
    }
    std::io::stderr().flush()?;
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let l = line.trim();
    Ok(Some(if l.is_empty() { default.unwrap_or("").to_string() } else { l.to_string() }))
}

fn init_cmd(explicit: Option<&std::path::Path>, retail: Option<PathBuf>, repo: Option<String>, pubkey: Option<String>, work: Option<PathBuf>) -> Result<()> {
    use std::io::IsTerminal;
    let path = config::resolve_path(explicit)?;
    let mut cfg = if path.exists() { Config::load(Some(&path))? } else { Config::default() };
    let interactive = std::io::stdin().is_terminal();
    let detected = config::detect_retail();
    if interactive {
        eprintln!("Setting up {} (Enter accepts the value in brackets)", path.display());
        if detected.len() > 1 {
            eprintln!("Forged Alliance installs found:");
            for d in &detected {
                eprintln!("  {}", d.display());
            }
        }
    }
    let s = |p: Option<PathBuf>| p.map(|p| p.to_string_lossy().into_owned());
    let mut flags: std::collections::HashMap<&str, Option<String>> = [("retail", s(retail)), ("repo", repo), ("pubkey", pubkey), ("work", s(work))].into();
    // (key, question, built-in default, required)
    let questions: [(&str, &str, Option<String>, bool); 7] = [
        ("retail", "Forged Alliance install folder", detected.first().map(|d| d.display().to_string()), true),
        ("repo", "Repository URL or directory", None, true),
        ("pubkey", "Root public key (hex or key file)", None, true),
        ("work", "Work directory for the download cache and installed versions", config::default_work().map(|d| d.display().to_string()), false),
        ("channel", "Channel (stable, develop)", Some(DEFAULT_CHANNEL.to_string()), false),
        ("cache_mb", "Download cache limit in MB (0 = unlimited)", Some(config::DEFAULT_CACHE_MB.to_string()), false),
        ("keep_trees", "Installed versions to keep (0 = all)", Some(config::DEFAULT_KEEP_TREES.to_string()), false),
    ];
    for (key, label, builtin, required) in questions {
        if let Some(v) = flags.remove(key).flatten() {
            cfg.set(key, &v)?;
            continue;
        }
        let existing = cfg.get(key)?;
        if !interactive {
            if required && existing.is_none() {
                bail!("{key} is missing: give --{key} <value> (or run `init` on a terminal)");
            }
            continue;
        }
        let default = existing.clone().or(builtin.clone());
        loop {
            match prompt(label, default.as_deref())? {
                None => bail!("no input; {key} not set (nothing written)"),
                Some(v) if v.is_empty() && !required => break,
                Some(v) if v.is_empty() => eprintln!("{key} is required"),
                // the built-in default stays implicit, so a later change of it takes effect
                Some(v) if existing.is_none() && Some(&v) == builtin.as_ref() && !required => break,
                Some(v) => match cfg.set(key, &v) {
                    Ok(()) => break,
                    Err(e) => eprintln!("{e:#}"),
                },
            }
        }
    }
    // an S3 repository is the only reason to ask for its endpoint
    if interactive && cfg.repo.as_deref().is_some_and(|r| r.starts_with("s3://")) {
        for (key, label) in [("s3_endpoint", "S3 endpoint URL (empty = AWS)"), ("s3_region", "S3 region (empty = default)")] {
            let existing = cfg.get(key)?;
            loop {
                match prompt(label, existing.as_deref())? {
                    None => bail!("no input; {key} not set (nothing written)"),
                    Some(v) if v.is_empty() => break,
                    Some(v) => match cfg.set(key, &v) {
                        Ok(()) => break,
                        Err(e) => eprintln!("{e:#}"),
                    },
                }
            }
        }
    }
    cfg.save(&path)?;
    say(format_args!("wrote {}", path.display()));
    config_cmd(ConfigCmd::Show, explicit)?;
    say("next: faf-deltaforge install");
    Ok(())
}

fn config_cmd(c: ConfigCmd, explicit: Option<&std::path::Path>) -> Result<()> {
    let path = config::resolve_path(explicit)?;
    match c {
        ConfigCmd::Path => say(path.display()),
        ConfigCmd::Show => {
            let cfg = if path.exists() { Config::load(Some(&path))? } else { Config::default() };
            say(format_args!("# {}{}", path.display(), if path.exists() { "" } else { " (not created yet)" }));
            for k in config::KEYS {
                if let Some(v) = cfg.get(k)? {
                    say(format_args!("{k} = {v}"));
                }
            }
            if cfg.work.is_none() {
                if let Some(w) = config::default_work() {
                    say(format_args!("# work not set, default: {}", w.display()));
                }
            }
        }
        ConfigCmd::Set { key, value } => {
            let mut cfg = if path.exists() { Config::load(Some(&path))? } else { Config::default() };
            cfg.set(&key, &value)?;
            cfg.save(&path)?;
            say(format_args!("{key} = {} ({})", cfg.get(&key)?.unwrap_or_default(), path.display()));
        }
        ConfigCmd::Unset { key } => {
            let mut cfg = if path.exists() { Config::load(Some(&path))? } else { Config::default() };
            cfg.unset(&key)?;
            cfg.save(&path)?;
            say(format_args!("{key} unset ({})", path.display()));
        }
    }
    Ok(())
}

fn run(cmd: Cmd, config_path: Option<&std::path::Path>) -> Result<()> {
    match cmd {
        Cmd::Publish { inp, repo, channel, keep, rewrite, versions, level, gate, exe_anchor_every, sign_key, repo_id, index_valid_days } => {
            let inputs = inp.inputs();
            let mut versions = versions;
            versions.extend(inputs.releases.iter().map(|r| r.version));
            if versions.is_empty() {
                bail!("nothing to publish: give --versions and/or --release");
            }
            let cfg = PublishConfig { channel, keep, rewrite, versions, level, exe_anchor_every, gate: gate.config(), sign: SignConfig { key: sign_key, repo_id, valid_days: index_valid_days } };
            say(publish::publish(&inputs, &repo, &cfg)?);
            Ok(())
        }
        Cmd::Push { from, to, s3 } => {
            say(publish::push::push(&from, &s3.repo(&to)?)?);
            Ok(())
        }
        Cmd::Gc { repo, s3, delete, grace_hours, check } => {
            let r = publish::gc::gc(&s3.repo(&repo)?, &publish::gc::GcConfig { delete, grace_secs: grace_hours * 3600 })?;
            say(&r);
            if check && !r.complete() {
                bail!("repository incomplete: {} missing, {} with a wrong size", r.missing.len(), r.wrong_size.len());
            }
            Ok(())
        }
        Cmd::Install { repo, s3, pubkey, insecure, retail, work, channel, version, cache_mb, keep_trees, rescan, json } => {
            let cfg = Config::load(config_path)?;
            let repo = repo.or_else(|| cfg.repo.clone()).ok_or_else(|| anyhow::anyhow!("give the repository with --repo <dir|url> or `faf-deltaforge config set repo <dir|url>`"))?;
            let s3 = s3.with_config(&cfg);
            let pubkey = pubkey.or_else(|| cfg.pubkey.clone());
            let root_key = match (&pubkey, insecure) {
                (Some(p), false) => Some(sign::load_public_key(p)?),
                (None, true) => None,
                // an --insecure typed on the command line wins over a configured key
                (Some(_), true) if cfg.pubkey.is_some() && pubkey == cfg.pubkey => None,
                (Some(_), true) => bail!("--pubkey and --insecure exclude each other"),
                (None, false) => bail!("give the trusted root public key with --pubkey <hex|file> or `config set pubkey` (or --insecure for development)"),
            };
            let retail = need_retail(retail, &cfg)?;
            let work = work_dir(work, &cfg)?;
            let channel = channel.or_else(|| cfg.channel.clone()).unwrap_or_else(|| DEFAULT_CHANNEL.to_string());
            let cache_mb = cache_mb.or(cfg.cache_mb).unwrap_or(config::DEFAULT_CACHE_MB);
            let keep_trees = keep_trees.or(cfg.keep_trees).unwrap_or(config::DEFAULT_KEEP_TREES);
            let o = client::InstallOptions { retail_root: &retail, work: &work, channel: &channel, version, cache_limit: cache_mb.saturating_mul(1 << 20), rescan, keep_trees, root_key: root_key.as_ref() };
            let repo = s3.repo(&repo)?;
            if json {
                let r = client::install_with(&repo, &o, &emit)?;
                emit(Event::Done { channel: r.channel, version: r.version, tree: r.tree.to_string_lossy().into_owned(), download_bytes: r.download_bytes, seconds: r.seconds });
            } else {
                say(client::install(&repo, &o)?);
            }
            Ok(())
        }
        Cmd::Verify { inp, retail, work, channel, version } => {
            let cfg = Config::load(config_path)?;
            let retail = need_retail(retail, &cfg)?;
            let work = work_dir(work, &cfg)?;
            let channel = channel.or_else(|| cfg.channel.clone()).unwrap_or_else(|| DEFAULT_CHANNEL.to_string());
            let r = verify::verify(&inp.inputs(), &retail, &work, &channel, version)?;
            say(&r);
            if !r.ok() {
                bail!("verification failed");
            }
            Ok(())
        }
        Cmd::Config(c) => config_cmd(c, config_path),
        Cmd::Init { retail, repo, pubkey, work } => init_cmd(config_path, retail, repo, pubkey, work),
        Cmd::Keygen { out } => {
            let pk = sign::keygen(&out)?;
            say(format_args!("wrote {} (keep secret) and {}\npublic key: {}", out.with_extension("key").display(), out.with_extension("pub").display(), hex(pk.as_bytes())));
            Ok(())
        }
        Cmd::Delegate { root_key, release_pub, repo_id, valid_days, out } => {
            let k = sign::delegate(&root_key, &release_pub, &repo_id, valid_days, &out)?;
            say(format_args!("wrote {} (sequence {}, valid {valid_days} days, repo id {})", out.display(), k.sequence, k.repo_id));
            for e in &k.keys {
                say(format_args!("  release key {} may sign: {}", e.key, e.channels.join(", ")));
            }
            Ok(())
        }
        Cmd::ScanRetail { root, out } => legacy::retail::scan(&root, &out),
        Cmd::DiffRetail { a, b, limit } => legacy::retail::diff(&a, &b, limit),
        Cmd::ScanFaf { inp, out, skip_md5 } => analysis::faf_scan::run(&inp.inputs(), &out, !skip_md5),
        Cmd::Simulate { inp, report, out, level } => analysis::simulate::run(&inp.inputs(), &out, level, &report.versions(&[3630, 3700, 3750, 3800])),
        Cmd::BuildManifests { inp, work, out, level } => analysis::manifest::run(&inp.inputs(), &work, &out, level),
        Cmd::Compliance { inp, out, mdiv, min_cover, min_windows } => analysis::compliance::run(&inp.inputs(), &out, mdiv, min_cover, min_windows),
        Cmd::FinalCheck { inp, out, mdiv } => analysis::finalcheck::run(&inp.inputs(), &out, mdiv),
        Cmd::Keyframes { inp, report, out, level } => analysis::keyframes::run(&inp.inputs(), &out, level, &report.versions(&[3700, 3750, 3781])),
        Cmd::Exe { inp, out, level, mdiv } => analysis::exe::run(&inp.inputs(), &out, level, mdiv),
        Cmd::ExeLeak { inp, out, mdiv } => analysis::exeleak::run(&inp.inputs(), &out, mdiv),
        Cmd::EditionDiff { inp, level } => analysis::editiondiff::run(&inp.inputs(), level),
        Cmd::MountCheck { inp, out } => analysis::mountcheck::run(&inp.inputs(), &out),
        Cmd::Hiding { inp, out } => analysis::hiding::run(&inp.inputs(), &out),
    }
}
