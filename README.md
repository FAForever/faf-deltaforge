# faf-deltaforge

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
cargo build --release          # binary: target/release/faf-deltaforge
cargo test --release           # unit + end-to-end tests on a synthetic game (see Tests)
```

Needs a current Rust toolchain (tested with cargo 1.99).

**Output.** A command's result (its report) goes to stdout, progress and diagnostics to stderr. The
log level is `info` by default; `-v` adds debug output, `-vv` trace, `-q` shows only warnings, `-qq`
only errors. `FAF_DELTAFORGE_LOG` takes an env_logger filter and overrides the flags, e.g.
`FAF_DELTAFORGE_LOG=gate=debug` lists every recipe the compliance gate drops (very chatty).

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

### Example: a repository from scratch

Everything below runs from the repository root. Defaults point at the paths in the inputs table; on
another machine set the three environment variables (or pass `--dir`, `--baseline`, `--roots`).

```sh
cargo build --release
export PATH="$PWD/target/release:$PATH"
STEAM="$HOME/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance"
GOG="$HOME/faf/faf-gog"
export FAF_DELTAFORGE_LEGACY_DIR="$HOME/faf/legacy-featured-mod-files/updates_faf_files"
export FAF_DELTAFORGE_BASELINES=out/steam.jsonl,out/gog.jsonl   # same order as FAF_DELTAFORGE_ROOTS
export FAF_DELTAFORGE_ROOTS="$STEAM,$GOG"

# 1. Inventories of the retail editions the repository supports (committed in out/; redo if they
#    change or you add an edition). About 2 s each.
faf-deltaforge scan-retail "$STEAM" -o out/steam.jsonl
faf-deltaforge scan-retail "$GOG" -o out/gog.jsonl

# 2. Check the legacy files against the MD5s in the version table (reads all 49 GB; the 3832 lesson:
#    the tables themselves can be wrong, see DESIGN-NEXT.md 4.13)
faf-deltaforge scan-faf

# 3. Find retail content inside FAF files: writes out/derived_sources.csv, which publish uses as
#    extra patch sources. Without it publish uses same-path sources only and more recipes fail the gate.
faf-deltaforge compliance

# 4. Keys, once. The root key signs only keys.json: keep root.key offline. Release keys sign the
#    channel indexes and live with the publisher; a CI key may be limited to develop.
faf-deltaforge keygen --out keys/root          # writes keys/root.key + keys/root.pub
faf-deltaforge keygen --out keys/release
faf-deltaforge keygen --out keys/ci
faf-deltaforge delegate --root-key keys/root.key --out work/repo/keys.json \
    --release-pub keys/release.pub --release-pub keys/ci.pub=develop

# 5. Publish into the stable channel (the default). One run with all versions: the exe chain then
#    has a single retail anchor. 197 versions with rows, 3608..3840:
VERSIONS=$(cut -d, -f3 data/updates_faf_files.csv | awk '$1 >= 3608' | sort -nu | paste -sd,)
faf-deltaforge publish --repo work/repo --versions "$VERSIONS" --sign-key keys/release.key \
    --max-leak 131072 --leak-report out/leak_gate.csv
#    Fails if the compliance gate leaves an edition without a usable recipe; the report names them.

# 6. Optional: upload to an S3-compatible bucket (blobs first, channel indexes last; never deletes)
export AWS_ACCESS_KEY_ID=...  AWS_SECRET_ACCESS_KEY=...
faf-deltaforge push --from work/repo --to s3://bucket/faf --s3-endpoint https://s3.example.org
#    ... or serve the directory over HTTP for a test:
python3 -m http.server -d work/repo 8080 &

# 7. Client: install a version against a local retail install. --repo is a directory, an
#    http(s) URL or s3://bucket/prefix; only keys/root.pub has to ship with the client.
#    --channel defaults to stable, --version to the channel's newest.
faf-deltaforge install --repo http://localhost:8080 --pubkey keys/root.pub \
    --retail "$STEAM" --work work/client-steam --version 3840
#    -> work/client-steam/trees/stable/3840/ (overlay files) + mounts.json (what to mount, in order)
faf-deltaforge install --repo http://localhost:8080 --pubkey keys/root.pub \
    --retail "$STEAM" --work work/client-steam --version 3838   # a replay: reuses the store, downloads only what differs

# 8. Development check: the installed tree equals the files the engine sees with the legacy zips
faf-deltaforge verify --retail "$STEAM" --work work/client-steam --version 3840
```

**Later releases.** Publish into the same `--repo` with the full version list plus the new versions:
publishing is deterministic, existing blobs are not rewritten, unchanged manifests keep their packed
and delta blobs, and the index sequence increases. A run with only the new version would give its exe
a fresh retail anchor instead of a patch from the previous build. Re-sign at least every
`--index-valid-days` (default 30) by publishing again, or clients refuse the expired index.
Then `push` again. A new release key only needs a new `delegate` with the root key; `delegate`
writes the complete list, so name every key that should keep signing.

**A develop channel.** Snapshots are builds with increasing numbers in their own channel; the
newest N stay, older ones are dropped from the index and later garbage-collected. Blobs are shared
with stable, so content both channels have is stored and downloaded once.

```sh
# each CI run: the retained window of builds in one run (until the release importer exists)
faf-deltaforge publish --repo work/repo --channel develop --keep 10 --versions "$WINDOW" \
    --sign-key keys/ci.key --index-valid-days 7
faf-deltaforge push --from work/repo --to s3://bucket/faf --s3-endpoint https://s3.example.org

# garbage collection, in the same job (never concurrently with publish or push)
faf-deltaforge gc --repo s3://bucket/faf --s3-endpoint https://s3.example.org            # dry run
faf-deltaforge gc --repo s3://bucket/faf --s3-endpoint https://s3.example.org --delete   # after 24 h grace
faf-deltaforge gc --repo work/repo --delete                                               # publisher copy too

# player
faf-deltaforge install --repo https://cdn.example/faf --pubkey keys/root.pub --retail "$STEAM" \
    --work work/client-steam --channel develop
```

`gc` deletes an object only after it has been unreferenced for `--grace-hours` (default 24, so
clients that fetched an older index can finish), refuses to delete anything if an index or listed
manifest cannot be read, and never touches keys outside `blobs/` and `channels/`. `gc --check` fails
if a referenced object is missing or has a wrong size (it compares sizes, not contents). Stable
produces garbage only after republishing with other settings, an input fix or an aborted push.

`scripts/e2e-real.sh` runs steps 4, 5, 7 and 8 for a few versions on both editions.

How it works (repository format, publish stages, compliance gate, install, client cache, trust model,
invariants): [`ARCHITECTURE.md`](ARCHITECTURE.md). Measured results: [`DESIGN-NEXT.md`](DESIGN-NEXT.md) 4.13.

**Options worth knowing** (`--help` lists all):

- `publish`: `--max-leak` / `--max-leak-exe` are the compliance budgets per recipe (default 64 KiB for
  overlay files, 1 MiB for exe anchors; placeholders until counsel sets them; the real history needs
  `--max-leak 131072`). `--allow-leak-violations` publishes anyway and reports, `--leak-report` names the
  CSV, `--exe-anchor-every N` adds periodic retail anchors to the exe chain. The index expires after
  `--index-valid-days` (default 30); publish again to re-sign. Without `--sign-key` the index is
  unsigned and clients need `--insecure`.
- `publish`: `--channel` (default `stable`) and `--keep N` (retention, default 0 = keep all). A
  directory with the layout from before channels (`index.json` at the top) is refused: publish into a
  new one. Manifests a channel already has are never changed unless `--rewrite` is given.
- `--release <version>=<dir|zip>[:<exe>]` (repeatable, `publish` and `verify`): a version from an fa
  repo tree instead of the legacy files, e.g. `git -C ../fa archive --format=zip -o $PWD/work/fa-3719.zip 3719`
  and `--release 3719=work/fa-3719.zip`. Prefer zips: they are read in place, while an unpacked tree
  costs thousands of files (inodes) per version. Folders become parts as in the deployment; missing
  folders and a missing exe keep the previous version's.
- `install`: `--pubkey <root public key>` is required (or `--insecure` for development).
  `--channel` (default `stable`), `--version` (default: the channel's newest). `--cache-mb` limits the
  content store (default 3072, 0 = unlimited), `--keep-trees` the number of version trees kept per
  channel (default 3); `--rescan` re-indexes the retail install.
- `delegate`: `--release-pub <key>[=<channel>,...]`, repeatable; without channels a key may sign all.
- `<repo>` is a directory, `http(s)://host/base` or `s3://bucket/prefix`. For S3 give `--s3-endpoint`
  (or `$AWS_ENDPOINT_URL`) and optionally `--s3-region` (or `$AWS_REGION`); URLs are path-style
  (MinIO, R2, Ceph). Requests are signed with AWS Signature V4 if `AWS_ACCESS_KEY_ID` /
  `AWS_SECRET_ACCESS_KEY` (and optionally `AWS_SESSION_TOKEN`) are set, otherwise anonymous.
- `verify` needs the legacy files: a development check, not for players (`--channel`, default `stable`).
- `gc`: `--repo` (directory or `s3://`), `--delete`, `--grace-hours`, `--check`.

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
scripts/fa-repo-test.sh                   # stable from fa tags, develop CI rounds with retention + gc (FA=../fa)
```
