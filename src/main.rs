//! Command line. Only argument parsing and dispatch; the work is in the library (`src/lib.rs`).
use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

use deltaforge_nx::legacy::release::Release;
use deltaforge_nx::legacy::Inputs;
use deltaforge_nx::publish::{GateConfig, PublishConfig, SignConfig};
use deltaforge_nx::repo::format::DEFAULT_CHANNEL;
use deltaforge_nx::repo::{sign, transport, Repo};
use deltaforge_nx::{analysis, client, legacy, publish, verify};

/// Inputs shared by most commands. Defaults are the test machine's paths; override with the flags or
/// the environment variables.
#[derive(Args, Clone)]
struct InputArgs {
    /// Directory with the legacy FAF files
    #[arg(long, env = "DFNX_LEGACY_DIR", default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
    dir: PathBuf,
    #[arg(long, default_value = "data/updates_faf_files.csv")]
    files_csv: PathBuf,
    #[arg(long, default_value = "data/updates_faf.csv")]
    logical_csv: PathBuf,
    /// Retail inventories (JSONL from scan-retail), one per edition
    #[arg(long, env = "DFNX_BASELINES", value_delimiter = ',', default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
    baseline: Vec<PathBuf>,
    /// Retail install roots, same order as --baseline
    #[arg(long, env = "DFNX_ROOTS", value_delimiter = ',', default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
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
    fn repo(self, spec: &str) -> Result<Repo> {
        Repo::parse(spec, &transport::Opts { s3_endpoint: self.s3_endpoint, s3_region: self.s3_region, s3_credentials: transport::Credentials::FromEnv })
    }
}

#[derive(Args)]
struct GateArgs {
    /// Max retail bytes a single overlay recipe may carry (lower-bound measurement)
    #[arg(long, default_value_t = 65536)]
    max_leak: u64,
    /// Same for an exe recipe (bsdiff anchors need a literal budget, see DESIGN-NEXT.md 4.12)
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
#[command(name = "deltaforge-nx", about = "Next-generation FAF patching: prototype (publish/install/verify) and measurements")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    // ------------------------------------------------------------------ prototype
    /// Server: publish versions into a channel of a static repository (manifests + blobs + index)
    Publish {
        #[command(flatten)]
        inp: InputArgs,
        /// Repository directory to write
        #[arg(long, default_value = "work/repo")]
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
        #[arg(long, default_value = "work/repo")]
        from: PathBuf,
        #[arg(long)]
        to: String,
        #[command(flatten)]
        s3: S3Args,
    },
    /// Server: remove objects no channel references (dry run unless --delete); checks completeness
    Gc {
        /// Repository: directory or s3://bucket/prefix
        #[arg(long, default_value = "work/repo")]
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
    Install {
        /// Repository: directory, http(s)://host/base, or s3://bucket/prefix
        #[arg(long, default_value = "work/repo")]
        repo: String,
        #[command(flatten)]
        s3: S3Args,
        /// Trusted root public key (hex or file)
        #[arg(long)]
        pubkey: Option<String>,
        /// Install without verifying signatures (development only)
        #[arg(long)]
        insecure: bool,
        /// Retail install root (read only)
        #[arg(long)]
        retail: PathBuf,
        /// Work directory (retail index, content store, trees)
        #[arg(long)]
        work: PathBuf,
        #[arg(long, default_value = DEFAULT_CHANNEL)]
        channel: String,
        /// Version to install (default: the channel's newest)
        #[arg(long)]
        version: Option<u32>,
        /// Content store limit in MB (0 = unlimited): contents no kept tree references are evicted (least
        /// recently used first); if still over, the oldest trees (never the current one) are removed
        #[arg(long, default_value_t = 3072)]
        cache_mb: u64,
        /// Keep the trees of this many most recently installed versions per channel (0 = all); pruned
        /// trees are rebuilt from the store without downloads
        #[arg(long, default_value_t = 3)]
        keep_trees: usize,
        #[arg(long)]
        rescan: bool,
    },
    /// End-to-end check of an installed tree against the legacy FAF files
    Verify {
        #[command(flatten)]
        inp: InputArgs,
        #[arg(long)]
        retail: PathBuf,
        #[arg(long)]
        work: PathBuf,
        #[arg(long, default_value = DEFAULT_CHANNEL)]
        channel: String,
        #[arg(long)]
        version: u32,
    },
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
        #[arg(long, default_value = "work/repo/keys.json")]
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

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Publish { inp, repo, channel, keep, rewrite, versions, level, gate, exe_anchor_every, sign_key, repo_id, index_valid_days } => {
            let inputs = inp.inputs();
            let mut versions = versions;
            versions.extend(inputs.releases.iter().map(|r| r.version));
            if versions.is_empty() {
                bail!("nothing to publish: give --versions and/or --release");
            }
            let cfg = PublishConfig { channel, keep, rewrite, versions, level, exe_anchor_every, gate: gate.config(), sign: SignConfig { key: sign_key, repo_id, valid_days: index_valid_days } };
            publish::publish(&inputs, &repo, &cfg).map(drop)
        }
        Cmd::Push { from, to, s3 } => publish::push::push(&from, &s3.repo(&to)?).map(drop),
        Cmd::Gc { repo, s3, delete, grace_hours, check } => {
            let r = publish::gc::gc(&s3.repo(&repo)?, &publish::gc::GcConfig { delete, grace_secs: grace_hours * 3600 })?;
            if check && !r.complete() {
                bail!("repository incomplete: {} missing, {} with a wrong size", r.missing.len(), r.wrong_size.len());
            }
            Ok(())
        }
        Cmd::Install { repo, s3, pubkey, insecure, retail, work, channel, version, cache_mb, keep_trees, rescan } => {
            let root_key = match (&pubkey, insecure) {
                (Some(p), false) => Some(sign::load_public_key(p)?),
                (None, true) => None,
                (Some(_), true) => bail!("--pubkey and --insecure exclude each other"),
                (None, false) => bail!("give the trusted root public key with --pubkey <hex|file> (or --insecure for development)"),
            };
            let o = client::InstallOptions { retail_root: &retail, work: &work, channel: &channel, version, cache_limit: cache_mb.saturating_mul(1 << 20), rescan, keep_trees, root_key: root_key.as_ref() };
            client::install(&s3.repo(&repo)?, &o).map(drop)
        }
        Cmd::Verify { inp, retail, work, channel, version } => {
            if !verify::verify(&inp.inputs(), &retail, &work, &channel, version)?.ok() {
                bail!("verification failed");
            }
            Ok(())
        }
        Cmd::Keygen { out } => sign::keygen(&out),
        Cmd::Delegate { root_key, release_pub, repo_id, valid_days, out } => sign::delegate(&root_key, &release_pub, &repo_id, valid_days, &out),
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
