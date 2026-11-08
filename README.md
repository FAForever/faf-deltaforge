# deltaforge-nx

Measurement test field and working prototype for the next-generation FAF patching system
(successor of BiReUS and of the never-released Java Deltaforge).

**Problem.** A FAF version is a small overlay on top of the retail game (Supreme Commander: Forged
Alliance, Steam or GOG). We may not distribute any original game content. Derived files may only be
shipped as patches against content the client already has locally. Players must be able to run old
versions (replays) as well as the current one, and the current version has to stay small to download.

**Approach.** Content-addressed graph. Every file is a node (SHA-256). A target is produced from
sources plus a recipe (`zstd` full file, `zstd-patch` against retail/previous content, `bsdiff` for the
exe, `copy` from retail). The retail files are roots that exist only on the client. The client picks the
cheapest recipe whose sources it holds. The server is plain static files (a directory, any HTTP
server, a CDN or an S3-compatible bucket).

Read first: [`DESIGN-NEXT.md`](DESIGN-NEXT.md) (requirements, findings, decisions, measured results)
and [`ARCHITECTURE.md`](ARCHITECTURE.md) (how the application is built). [`CLAUDE.md`](CLAUDE.md) holds
the project rules and the facts about the input data.

## Hard rule

Never distribute copyrighted original content. Patches are generated against local retail files, and
nothing original is uploaded. The one agreed exception is a measured, per-patch leak budget for exe
anchors (see DESIGN-NEXT.md 4.12). Counsel should confirm it before release.

## Build

```
cargo build --release          # binary: target/release/deltaforge-nx
cargo test --release           # unit + end-to-end tests on a synthetic game (see Tests)
```

Needs a current Rust toolchain (tested with cargo 1.99).

## Inputs (all local, none are in the repo)

| Input | Default location |
|---|---|
| Steam retail | `~/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance` |
| GOG retail | `~/faf/faf-gog` |
| FAF legacy files (2303 files, 49 GB) | `~/faf/legacy-featured-mod-files/updates_faf_files` |
| Version tables | `data/updates_faf.csv`, `data/updates_faf_files.csv` (committed) |
| Retail inventories | `out/steam.jsonl`, `out/gog.jsonl` (committed, made by `scan-retail`) |

Version resolution: FAF version N uses, for each logical file (fileId), the row with the highest
`version` <= N. `.nxt` / `.nx2` files are plain zips with a full snapshot of one mod part.

## The prototype: publish, push, install, verify

```
# 0. One-time: root key (keep offline) and release key; the root key delegates the release key
deltaforge-nx keygen --out keys/root
deltaforge-nx keygen --out keys/release
deltaforge-nx delegate --root-key keys/root.key --release-pub keys/release.pub --out work/repo/keys.json

# 1. Server side: build a static repository for some versions (needs retail + legacy files)
deltaforge-nx publish --repo work/repo --versions 3830,3838,3840 --sign-key keys/release.key [--level 10]

# 2. Optional: upload it to an S3-compatible bucket
export AWS_ACCESS_KEY_ID=...  AWS_SECRET_ACCESS_KEY=...
deltaforge-nx push --from work/repo --to s3://bucket/prefix --s3-endpoint https://s3.example.org

# 3. Client side: build the tree for a version from a repository and a local retail install
deltaforge-nx install --repo <dir | https://host/base | s3://bucket/prefix> \
    --pubkey keys/root.pub --retail <retail root> --work <work dir> --version 3840 [--cache-mb N] [--keep-trees N] [--s3-endpoint URL]

# 4. Check an installed tree against the legacy FAF files
deltaforge-nx verify --retail <retail root> --work <work dir> --version 3840
```

How it works (repository format, publish stages, compliance gate, install, client cache, trust model,
invariants): [`ARCHITECTURE.md`](ARCHITECTURE.md). Measured results: [`DESIGN-NEXT.md`](DESIGN-NEXT.md) 4.13.

**Options worth knowing** (`--help` lists all):

- `publish`: `--max-leak` / `--max-leak-exe` are the compliance budgets per recipe (default 64 KiB for
  overlay files, 1 MiB for exe anchors; placeholders until counsel sets them; the real history needs
  `--max-leak 131072`). `--allow-leak-violations` publishes anyway and reports, `--leak-report` names the
  CSV, `--exe-anchor-every N` adds periodic retail anchors to the exe chain. The index expires after
  `--index-valid-days` (default 30); publish again to re-sign. Without `--sign-key` the index is
  unsigned and clients need `--insecure`.
- `install`: `--pubkey <root public key>` is required (or `--insecure` for development).
  `--cache-mb` limits the content store (default 3072, 0 = unlimited), `--keep-trees` the number of
  version trees kept (default 3); `--rescan` re-indexes the retail install.
- `<repo>` is a directory, `http(s)://host/base` or `s3://bucket/prefix`. For S3 give `--s3-endpoint`
  (or `$AWS_ENDPOINT_URL`) and optionally `--s3-region` (or `$AWS_REGION`); URLs are path-style
  (MinIO, R2, Ceph). Requests are signed with AWS Signature V4 if `AWS_ACCESS_KEY_ID` /
  `AWS_SECRET_ACCESS_KEY` (and optionally `AWS_SESSION_TOKEN`) are set, otherwise anonymous.
- `verify` needs the legacy files: a development check, not for players.

## Measurement commands

All of these read the inputs above and write reports and CSVs into `out/` (committed, so the numbers
in DESIGN-NEXT.md can be traced). Defaults for the shared options (`--dir`, `--files-csv`,
`--logical-csv`, `--baseline`, `--roots`, `-o/--out`) match the table of inputs. `--help` lists all.

| Command | Purpose |
|---|---|
| `scan-retail <root> -o f.jsonl` | Phase 1: inventory of every loose file and every `.scd`/zip entry (SHA-256), about 2 s |
| `diff-retail a b [--limit]` | Phase 1: compare two inventories by content hash (Steam vs GOG: only 7 differ) |
| `scan-faf [--skip-md5]` | Phase 2: resolve manifests for all versions 1..3840, classify entries vs retail, overlay sizes, change frequency |
| `compliance [--mdiv --min-cover --min-windows]` | Find retail content inside FAF files (rolling hash), write `derived_sources.csv` |
| `final-check [--mdiv]` | Residual leak against the final dictionaries (lower bound, not exact literals) |
| `simulate [--level]` | zstd patch-from sizes per content and download scenarios |
| `keyframes [--level]` | Keyframe policies, forward and reverse chains: storage vs download |
| `build-manifests` | Overlay-only manifests per version with full and delta zstd sizes |
| `edition-diff` | Patches against the GOG baseline vs the Steam baseline |
| `mount-check` | Engine mount order (first mounted wins, whitelists) vs the highest-fileId rule |
| `hiding` | Retail entries lost because their archive is no longer mounted |
| `exe [--level --mdiv]` | FAF exe builds vs retail exe and vs the previous build (zstd, bsdiff, leaks) |
| `exe-leak [--mdiv]` | Where the leaked exe bytes come from (client's other files, other edition) |

Typical order to reproduce from scratch: `scan-retail` for both editions, `scan-faf`, `compliance`,
then the rest. `compliance` must run before the commands that read `out/derived_sources.csv`.

## Source layout and tests

Code map and test levels: [`ARCHITECTURE.md`](ARCHITECTURE.md) sections 9 and 10.

```
cargo test --release                      # unit + end-to-end tests on a synthetic game, about 5 s
cargo llvm-cov --release --summary-only   # line coverage (about 90 %); --html for a browsable report
scripts/e2e-real.sh                       # publish, install, verify on the real inputs (VERSIONS=..., FRESH=1)
```
