//! deltaforge-nx: measurement test field. See ../BiReUS/DESIGN-NEXT.md
mod faf;
mod inventory;
mod manifest;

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
        Cmd::BuildManifests { dir, files_csv, logical_csv, baseline, work, out, level } => {
            manifest::run(&dir, &files_csv, &logical_csv, &baseline, &work, &out, level)
        }
        Cmd::ScanFaf { dir, files_csv, logical_csv, baseline, out, skip_md5 } => {
            faf::scan(&dir, &files_csv, &logical_csv, &baseline, &out, !skip_md5)
        }
    }
}
