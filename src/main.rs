//! deltaforge-nx: measurement test field and prototype. See DESIGN-NEXT.md
// CLI entry points take many paths/options and the analyses use ad-hoc tuple types on purpose
#![allow(clippy::too_many_arguments, clippy::type_complexity)]
mod compliance;
mod editiondiff;
mod exe;
mod exeleak;
mod faf;
mod finalcheck;
mod hiding;
mod inventory;
mod keyframes;
mod manifest;
mod proto;
mod remote;
mod mountcheck;
mod sign;
mod simulate;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "deltaforge-nx")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Phase 1: index every loose file and every .scd/zip entry of a retail install (JSONL).
    ScanRetail {
        /// Root directory of the installation
        root: PathBuf,
        /// Output JSONL file
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Phase 1: compare two inventories (by content hash).
    DiffRetail {
        a: PathBuf,
        b: PathBuf,
        /// Max differing entries to list
        #[arg(long, default_value_t = 40)]
        limit: usize,
    },
    /// Phase 2: resolve manifests for all FAF versions and classify against the retail baseline.
    ScanFaf {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        /// Baseline inventories (JSONL from scan-retail), repeatable
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        /// Skip the MD5 verification pass (reads all 49 GB otherwise)
        #[arg(long)]
        skip_md5: bool,
    },
    /// Phase 3: zstd patch-from sizes per distinct overlay content and download scenarios.
    Simulate {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        /// Baseline inventories; the FIRST is the one patches are generated from
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        /// Edition roots, same order as --baseline
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        /// Extra retail sources per content, from `compliance`
        #[arg(long, default_value = "out/derived_sources.csv")]
        derived: PathBuf,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Mount-order check: engine order (first mounted wins, whitelist) vs highest-fileId-wins.
    MountCheck {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
    },
    /// Final compliance check against final dictionaries (same-path source + derived extra sources).
    FinalCheck {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        #[arg(long, default_value = "out/derived_sources.csv")]
        derived: PathBuf,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 32)]
        mdiv: u64,
    },
    /// Overlay patches against the GOG baseline vs the Steam baseline.
    EditionDiff {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        #[arg(long, default_value = "out/derived_sources.csv")]
        derived: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Hiding question: retail entries lost because their archive is no longer mounted.
    Hiding {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
    },
    /// Prototype server: publish the given versions into a static repository (manifests + blobs).
    Publish {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        #[arg(long, default_value = "out/derived_sources.csv")]
        derived: PathBuf,
        /// Repository directory to write
        #[arg(long, default_value = "work/repo")]
        repo: PathBuf,
        /// Versions to publish, comma separated (each resolves to the files current at that version)
        #[arg(long, value_delimiter = ',', required = true)]
        versions: Vec<u32>,
        #[arg(long, default_value_t = 10)]
        level: i32,
        /// Compliance gate: max retail bytes a single overlay recipe may carry (lower-bound measurement)
        #[arg(long, default_value_t = 65536)]
        max_leak: u64,
        /// Compliance gate: same for an exe recipe (bsdiff anchors need a literal budget, see DESIGN-NEXT.md 4.12)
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
        /// Exe: emit retail-anchor recipes for every N-th build (0 = only for the first published build, all
        /// others chain from the previous build; 1 = every build is an anchor, the old behaviour)
        #[arg(long, default_value_t = 0)]
        exe_anchor_every: u32,
        /// Release signing key (hex file from `keygen`); without it index.json is unsigned
        #[arg(long)]
        sign_key: Option<PathBuf>,
        /// Repository id, bound into keys.json and index.json
        #[arg(long, default_value = "faf")]
        repo_id: String,
        /// Validity of index.json; the publisher has to re-sign before it expires
        #[arg(long, default_value_t = 30)]
        index_valid_days: u64,
        /// Where the gate writes its per-recipe leak list
        #[arg(long, default_value = "out/leak_gate.csv")]
        leak_report: PathBuf,
    },
    /// Prototype client: build the tree for a version from a repository and a local retail install.
    Install {
        /// Repository: directory, http(s)://host/base, or s3://bucket/prefix
        #[arg(long, default_value = "work/repo")]
        repo: String,
        /// S3-compatible endpoint (default: $AWS_ENDPOINT_URL or AWS); credentials from AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, anonymous without
        #[arg(long)]
        s3_endpoint: Option<String>,
        #[arg(long)]
        s3_region: Option<String>,
        /// Trusted root public key (hex or file); the repository's signatures are verified against it
        #[arg(long)]
        pubkey: Option<String>,
        /// Install without verifying signatures (development only)
        #[arg(long)]
        insecure: bool,
        /// Retail install root (read only)
        #[arg(long)]
        retail: PathBuf,
        /// Work directory (index, content store, trees)
        #[arg(long)]
        work: PathBuf,
        #[arg(long)]
        version: u32,
        /// Content store size limit in MB (0 = unlimited); least recently used unused content is evicted
        #[arg(long, default_value_t = 0)]
        cache_mb: u64,
        #[arg(long)]
        rescan: bool,
    },
    /// Generate an Ed25519 key pair: <OUT>.key (secret) and <OUT>.pub (public). Use one for the root, one for releases.
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    /// Root key signs keys.json: the release public keys that may sign index.json.
    Delegate {
        #[arg(long)]
        root_key: PathBuf,
        /// Release public key (hex or file), repeatable
        #[arg(long, required = true)]
        release_pub: Vec<String>,
        #[arg(long, default_value = "faf")]
        repo_id: String,
        #[arg(long, default_value_t = 365)]
        valid_days: u64,
        #[arg(long, default_value = "work/repo/keys.json")]
        out: PathBuf,
    },
    /// Upload a local repository directory to s3://bucket/prefix (or another directory).
    Push {
        #[arg(long, default_value = "work/repo")]
        from: PathBuf,
        #[arg(long)]
        to: String,
        #[arg(long)]
        s3_endpoint: Option<String>,
        #[arg(long)]
        s3_region: Option<String>,
    },
    /// End-to-end check of an installed tree against the legacy FAF files.
    Verify {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long)]
        retail: PathBuf,
        #[arg(long)]
        work: PathBuf,
        #[arg(long)]
        version: u32,
    },
    /// Exe analysis: FAF exe builds vs retail exe and vs previous build (zstd, bsdiff, leaks).
    Exe {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 9)]
        level: i32,
        #[arg(long, default_value_t = 32)]
        mdiv: u64,
    },
    /// Exe leak origin: are the retail bytes missing from the client's own exe in its other files?
    ExeLeak {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 8)]
        mdiv: u64,
    },
    /// Phase 3: keyframe policies (none / 20 / 30 / 50 %): storage and download sizes.
    Keyframes {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
        #[arg(long, default_value = "out/derived_sources.csv")]
        derived: PathBuf,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
    /// Phase 3: compliance check (retail content found in FAF files / patch literals).
    Compliance {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        /// Edition roots, same order as --baseline
        #[arg(long, default_values = ["/home/christian/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance", "/home/christian/faf/faf-gog"])]
        roots: Vec<PathBuf>,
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
    /// Build overlay-only manifests per version and measure zstd full/delta sizes.
    BuildManifests {
        #[arg(long, default_value = "/home/christian/faf/legacy-featured-mod-files/updates_faf_files")]
        dir: PathBuf,
        #[arg(long, default_value = "data/updates_faf_files.csv")]
        files_csv: PathBuf,
        #[arg(long, default_value = "data/updates_faf.csv")]
        logical_csv: PathBuf,
        #[arg(long, default_values = ["out/steam.jsonl", "out/gog.jsonl"])]
        baseline: Vec<PathBuf>,
        /// Scratch dir for the compressed manifests (not committed)
        #[arg(long, default_value = "work")]
        work: PathBuf,
        #[arg(short, long, default_value = "out")]
        out: PathBuf,
        #[arg(long, default_value_t = 19)]
        level: i32,
    },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().cmd {
        Cmd::ScanRetail { root, out } => inventory::scan(&root, &out),
        Cmd::DiffRetail { a, b, limit } => inventory::diff(&a, &b, limit),
        Cmd::Simulate { dir, files_csv, logical_csv, baseline, roots, derived, out, level } => {
            simulate::run(&dir, &files_csv, &logical_csv, &baseline, &roots, &derived, &out, level)
        }
        Cmd::ExeLeak { dir, files_csv, baseline, roots, out, mdiv } => exeleak::run(&dir, &files_csv, &baseline, &roots, &out, mdiv),
        Cmd::MountCheck { dir, files_csv, logical_csv, baseline, out } => mountcheck::run(&dir, &files_csv, &logical_csv, &baseline, &out),
        Cmd::FinalCheck { dir, files_csv, logical_csv, baseline, roots, derived, out, mdiv } => finalcheck::run(&dir, &files_csv, &logical_csv, &baseline, &roots, &derived, &out, mdiv),
        Cmd::EditionDiff { dir, files_csv, logical_csv, baseline, roots, derived, level } => editiondiff::run(&dir, &files_csv, &logical_csv, &baseline, &roots, &derived, level),
        Cmd::Hiding { dir, files_csv, logical_csv, baseline, out } => hiding::run(&dir, &files_csv, &logical_csv, &baseline, &out),
        Cmd::Publish { dir, files_csv, logical_csv, baseline, roots, derived, repo, versions, level, max_leak, max_leak_exe, leak_mdiv, no_leak_gate, allow_leak_violations, exe_anchor_every, sign_key, repo_id, index_valid_days, leak_report } => {
            let gc = proto::GateCfg { enabled: !no_leak_gate, mdiv: leak_mdiv, max_leak, max_leak_exe, allow_violations: allow_leak_violations, report: leak_report };
            proto::publish(&dir, &files_csv, &logical_csv, &baseline, &roots, &derived, &repo, &versions, level, &gc, exe_anchor_every, &proto::SignCfg { key: sign_key, repo_id, valid_days: index_valid_days })
        }
        Cmd::Install { repo, s3_endpoint, s3_region, pubkey, insecure, retail, work, version, cache_mb, rescan } => {
            let r = remote::Repo::parse(&repo, &remote::Opts { s3_endpoint, s3_region })?;
            let pk = match (&pubkey, insecure) {
                (Some(p), false) => Some(sign::load_public_key(p)?),
                (None, true) => None,
                (Some(_), true) => anyhow::bail!("--pubkey and --insecure exclude each other"),
                (None, false) => anyhow::bail!("give the trusted root public key with --pubkey <hex|file> (or --insecure for development)"),
            };
            proto::install(&r, &retail, &work, version, cache_mb, rescan, pk.as_ref())
        }
        Cmd::Keygen { out } => sign::keygen(&out),
        Cmd::Delegate { root_key, release_pub, repo_id, valid_days, out } => sign::delegate(&root_key, &release_pub, &repo_id, valid_days, &out),
        Cmd::Push { from, to, s3_endpoint, s3_region } => proto::push(&from, &remote::Repo::parse(&to, &remote::Opts { s3_endpoint, s3_region })?),
        Cmd::Verify { dir, files_csv, logical_csv, baseline, retail, work, version } => proto::verify(&dir, &files_csv, &logical_csv, &baseline, &retail, &work, version),
        Cmd::Exe { dir, files_csv, baseline, roots, out, level, mdiv } => exe::run(&dir, &files_csv, &baseline, &roots, &out, level, mdiv),
        Cmd::Keyframes { dir, files_csv, logical_csv, baseline, roots, derived, out, level } => {
            keyframes::run(&dir, &files_csv, &logical_csv, &baseline, &roots, &derived, &out, level)
        }
        Cmd::Compliance { dir, files_csv, logical_csv, baseline, roots, out, mdiv, min_cover, min_windows } => {
            compliance::run(&dir, &files_csv, &logical_csv, &baseline, &roots, &out, mdiv, min_cover, min_windows)
        }
        Cmd::BuildManifests { dir, files_csv, logical_csv, baseline, work, out, level } => {
            manifest::run(&dir, &files_csv, &logical_csv, &baseline, &work, &out, level)
        }
        Cmd::ScanFaf { dir, files_csv, logical_csv, baseline, out, skip_md5 } => {
            faf::scan(&dir, &files_csv, &logical_csv, &baseline, &out, !skip_md5)
        }
    }
}
