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

Read first: [`DESIGN-NEXT.md`](DESIGN-NEXT.md) (requirements, findings, decisions, prototype notes).
[`CLAUDE.md`](CLAUDE.md) holds the project rules and the facts about the input data.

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

**Repository layout** (everything is immutable except `index.json`):

```
keys.json                  root-signed list of release keys
index.json                 release-signed: per version the manifest's hash and size, plus the blobs of
                           the packed manifest (zstd) and of a delta from the previous version's manifest
manifests/<version>.json   overlay entries (path, hash, size, recipes) + retail archives the engine mounts
blobs/<sha256 hex>         patch, FAF-authored file, packed manifest or manifest delta, named by its hash
```

**`publish`** (server). Resolves each version, drops parts the engine never mounts, omits entries that
every edition's retail already provides, and writes recipes per entry (full `zstd`, `zstd-patch` with
the retail sources and optionally the previous version as dictionary, `bsdiff` for the exe, `copy`).
The exe is anchored to the retail exe only for the first published build; later builds are patches from
the previous build (`--exe-anchor-every N` adds periodic anchors).
Defaults for `--dir`, `--files-csv`, `--logical-csv`, `--baseline`, `--roots`, `--derived` match the
inputs above.

**Compliance gate** (on by default). `publish` measures, per recipe, the retail bytes that the blob
would have to carry because the recipe's sources lack them (lower bound, see DESIGN-NEXT.md). Recipes
over `--max-leak` (default 65536 B, overlay) or `--max-leak-exe` (default 1 MiB, exe anchors) are
not published, and publish fails if an edition would be left without a usable recipe unless
`--allow-leak-violations` is given. The per-recipe list goes to `--leak-report` (`out/leak_gate.csv`).
The budgets are placeholders until counsel sets them.

**Signing.** Two Ed25519 levels: the root key signs `keys.json` (the release keys allowed to sign), a
release key signs `index.json` (repo id, sequence, expiry, SHA-256 of every manifest). `install`
requires `--pubkey <root public key>` (or `--insecure` for development) and rejects bad or missing
signatures, undelegated keys, expired files, a different repo id, a lower sequence than it has seen
(rollback) and manifests that do not match the index. The index expires after `--index-valid-days`
(default 30) and must be re-signed by publishing again. Details and limits: DESIGN-NEXT.md 4.13.

**`push`**. Uploads blobs first (skipping those already present), then manifests, then `index.json`, so
a reader never sees a manifest whose blobs are missing. Re-running it is cheap.

**`install`** (client).
1. Indexes the retail install once (cached in `<work>/retail_index.jsonl`; `--rescan` forces it). Retail is
   never modified, and nothing is uploaded.
2. Verifies the signed index and gets the manifest the cheapest way: from its own copy (reinstall), by
   applying the delta chain to the newest manifest it holds (an update: ~10-150 KB instead of ~4 MB),
   or as the packed manifest (fresh: ~1 MB); every step is checked against the signed hash. Every
   download is capped at the size the signed index or manifest states.
3. For each distinct content hash picks the cheapest way to build it: a recipe whose sources it holds
   (retail content or content already in the store), or a chain of recipes through intermediate
   contents listed in the manifest's `aux` (the exe is chained from build to build; intermediates
   are built in memory and not stored). There is no fallback to a full download of derived content. If no
   recipe is usable it stops with "verify your game files".
4. Downloads the blob, checks its SHA-256, applies the recipe, checks the result's SHA-256 and writes
   it atomically into `<work>/store/<hex>`.
5. Hard-links (or copies) `<work>/trees/<version>/<path>` from the store and writes `mounts.json` last:
   the retail archives to mount, and the content hashes the tree uses (its references; a tree without
   it is incomplete and removed).
6. Cleans up: keeps the trees of the `--keep-trees` (default 3) most recently installed versions, then
   evicts store contents no remaining tree references, least recently used first, down to `--cache-mb`
   (default 3072, 0 = unlimited). If that is not enough, it removes the oldest trees (never the
   current one) and evicts again. Trees are removed whole and a store file only when no tree
   references it, so a tree never points at content the client no longer tracks; a removed version
   is rebuilt from whatever is still in the store. Same on every platform, with or without hard links.

`<repo>` can be a directory, `http(s)://` (plain GET) or `s3://bucket/prefix`. For S3, give
`--s3-endpoint` (or `$AWS_ENDPOINT_URL`) and optionally `--s3-region` (or `$AWS_REGION`). URLs are
path-style, so MinIO, R2 and Ceph should work. Requests are signed with AWS Signature V4 if
`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (and optionally `AWS_SESSION_TOKEN`) are set, otherwise
they are anonymous (public bucket). Network errors, 429 and 5xx are retried with backoff.
Integrity never depends on the transport: blob and result hashes are always checked.

**`verify`**. Rebuilds the engine-visible file set for the version from the legacy zips plus the
client's retail index and compares every path's hash, extra files and the exe. Needs the legacy files,
so it is a development check and not for end users.

### Measured results (versions 3689..3840, Steam and GOG)

Every checked install is byte-identical to the legacy reference (27,456 engine-visible paths at 3840,
0 wrong, 0 missing, 0 extra, exe identical).

| Case | Download |
|---|---|
| Fresh 3830 | 478 MB |
| Update 3830 to 3840 (incl. exe) | 16.6 MB |
| Fresh 3720 | 77 MB |
| 3761 to 3840 | 315 MB |

### Not done yet

Root key rotation and revocation, keyframes, chains for overlay content (the exe has multi-hop chains), exact patch literals (the gate is a lower bound), non-FAF-part files (`init_faf.lua`, DLLs), cache locking across concurrent
installs, resume of partial downloads, and testing against real AWS. See DESIGN-NEXT.md 4.13.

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

## Source layout

The crate is a library (`src/lib.rs`, which has the module map) plus a thin CLI (`src/main.rs`).

| Module | Content |
|---|---|
| `legacy/` | inputs: `history` (CSV rows, parts, classification), `retail` (inventories, `RetailIndex`), `mount` (version resolution, whitelists, engine mount rule), `derived` (derived_sources.csv) |
| `repo/` | the repository: `format` (manifest, recipes, validation), `sign` (Ed25519 keys/index, trust state), `transport` (directory, HTTP, S3 with SigV4) |
| `publish/` | server: stages in `mod.rs` (plan, hash, jobs, recipes, coverage, manifests, index), `gate` (compliance gate, dictionary repair), `push` |
| `client/` | install: `resolver` (cheapest recipe chain), `store` (work dir, lock, content store, eviction) |
| `verify.rs` | installed tree vs reference from the legacy zips |
| `util.rs`, `codec.rs`, `leak.rs` | shared: hashes/paths/atomic writes, zstd/bsdiff, retail window index |
| `analysis/` | the measurement commands (phases 1-3) |

## Tests

```
cargo test --release           # everything below, about 5 s
cargo llvm-cov --release --summary-only   # line coverage (about 90 %); --html for a browsable report
scripts/e2e-real.sh            # the same cycle on the real inputs (needs retail installs + legacy files)
```

- **Unit tests** next to the code: hashes and path checks, codecs, window sampling, CSV row dedup and
  version resolution, whitelists, manifest validation, resolver (cycles), content store, signing,
  SigV4.
- **End to end** (`tests/e2e.rs`) on a synthetic game built by `tests/common/mod.rs`: two retail
  editions and a three-version FAF history made of generated bytes, covering every recipe kind
  (copy, patch, full, derived new path, exe anchor + chain), hiding of a retail archive, an unmounted
  part and a duplicate CSV row. Tests: publish -> install -> verify on both editions (updates and a
  fresh install through the exe chain); signature attacks (tampered manifest, rollback, undelegated
  key, wrong root, expiry); damage (corrupt blob, written tree file, changed retail, hostile
  manifest, cache eviction); the compliance gate (strict budget fails, violations reported, disabled);
  push and HTTP transport; the CLI binary.
- **S3** (`tests/s3.rs`): push and install through a mock S3 that re-checks every SigV4 signature from
  the wire (wrong secret, session token, anonymous on private and public buckets, anonymous writes,
  503 retries, fast 404).
- **Analysis smoke test** (`tests/analysis_smoke.rs`): all measurement commands run through on the
  synthetic game; `simulate` and `keyframes` take `--targets/--last/--since` for the versions their
  download reports show (defaults: the real history).
- `scripts/e2e-real.sh`: signed publish, ascending install + verify on Steam and GOG (`VERSIONS=...`,
  `FRESH=1` for a fresh install of the last version through the whole exe chain).
