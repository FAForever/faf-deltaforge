# Architecture

How deltaforge-nx is built: components, data flow, the repository format between server and client,
the trust model, the client's local state, and the rules the code keeps. For *why* (requirements,
alternatives, measurements) read [`DESIGN-NEXT.md`](DESIGN-NEXT.md); for *how to run it* read
[`README.md`](README.md).

## 1. Goal and constraints

Bring a player's Supreme Commander: Forged Alliance install (Steam or GOG) to any FAF version, old or
new, quickly and with little download. Constraints that shape the architecture:

| Constraint | Consequence |
|---|---|
| Retail game content must never be distributed | The retail install is a *read-only input on the client*. FAF files derived from retail are shipped only as patches against content the client already has; a publish-time gate measures what a patch would carry. |
| Any version from any state (fresh, update, replay) | No version-to-version patch chains. Every file is a content-addressed node; the client picks the cheapest way to build each node from what it holds. |
| Cheap, robust hosting | The server is static files (directory, HTTP, CDN, S3). All logic is in `publish` (offline) and the client. |
| Untrusted mirrors | Everything the client uses is verified: signatures on the index, hashes on manifests, blobs and results, size caps on downloads. |
| Little client IO | No unpacking of archives to disk, no recompression. Retail archives are mounted in place; FAF files are stored once and hard-linked per version. |

## 2. Big picture

```
 PUBLISHER (offline, has the inputs)                       PLAYER
 ───────────────────────────────────                       ──────────────────────────────────────
 legacy FAF files ─┐                                       own retail install (Steam or GOG)
 version CSVs ─────┼─► publish ──► repository ──► push ──►  static host ──► install ──► work dir
 retail installs ──┘   (+ gate,    keys.json               (dir/HTTP/       (verify,    ├ store/
 (all editions)        signing)    index.json               S3/CDN)         resolve,    ├ trees/<v>/
                                   manifests/<v>.json                       build)      │  + mounts.json
                                   blobs/<sha256>                                       └ ...
                                                                                          │
                                                       launcher (not built yet) ◄─────────┘
                                                       mounts trees/<v> + listed retail archives

 DEVELOPMENT ONLY: verify (installed tree vs. legacy zips), analysis/* (measurements)
```

The publisher needs every retail edition and the legacy FAF history. The player needs only their own
retail install, the root public key, and the repository URL.

## 3. Core concepts

- **Content / node.** A file's bytes, identified by `sha256:<hex>` of the uncompressed content. The
  same content at several paths or in several versions is one node.
- **Recipe.** How to build a node: `codec` + ordered `sources` (content hashes) + optional `blob`.
  Codecs: `copy` (one source the client holds elsewhere), `zstd` (full, FAF-authored),
  `zstd-patch` (blob decoded with the concatenated sources as prefix), `bsdiff` (one source, used
  for the exe). A node usually has several recipes, e.g. one per retail edition and one from the
  previous version.
- **Roots.** Retail content: never shipped, present only on the client. Every recipe chain must end
  in roots or in content the client already built.
- **Overlay.** For one version, the files the engine sees whose content the mounted retail archives do
  not provide. Manifests list only the overlay plus the names of the retail archives the engine still
  mounts.
- **Mount plan.** Which FAF parts and retail archives a version mounts, and which part wins each path
  (`legacy::mount`: sorted part order, first mounted wins, whitelists from the version's init file).
- **Aux nodes.** Intermediate contents a chain needs that are not part of the version (earlier exe
  builds). Built in memory, never stored.
- **Tree.** The client's materialised overlay for one version: hard links (or copies) into its store.

## 4. The repository (contract between server and client)

```
keys.json                  envelope, signed by the ROOT key: repo id, expiry, allowed release keys
index.json                 envelope, signed by a RELEASE key: repo id, sequence, issued/expires,
                           per version: manifest sha256 + size, packed blob, delta blob (from previous)
manifests/<version>.json   the manifest (plain JSON; also reachable as packed or delta blobs)
blobs/<sha256 hex>         recipe payloads, packed manifests, manifest deltas; named by content hash
```

Everything except `index.json` is immutable and content-addressed; `keys.json` changes only when the
root key re-delegates. An envelope is `{payload, key?, sig}` where `payload` is the exact signed JSON
text (no canonicalisation).

**Manifest** (`repo::format`): `format`, `version`, `mounted_retail` (archive names in mount order),
`entries` (nodes: `path`, `hash`, `size`, `recipes`), `aux` (intermediate nodes). Clients reject a
manifest that fails `Manifest::validate`: hashes must be `sha256:<64 hex>`, paths relative without
`..`, archive names plain, recipe shapes must match their codec, sizes at most 1 GiB. Unknown codecs
are skipped (forward compatibility); an unknown `format` is refused.

**Index entry** (`repo::sign::IndexEntry`): `sha256` and `size` of the plain manifest, `packed`
(`{blob, size}`: the manifest as a zstd frame) and `delta` (`{from, blob, size}`: a zstd patch
against the manifest of the previous published version). Both are optional fields (absent in older
indexes). An unsigned repository (`publish` without `--sign-key`, development only) has a plain list of
versions as index; clients then need `--insecure` and read `manifests/<v>.json` directly.

## 5. Server: `publish`

`publish` (`src/publish/`) runs on the publisher's machine as a pipeline of stages over a shared
context (inputs, parsed history, one `RetailIndex` per edition, derived sources, gate, blob writer):

| Stage | What it does |
|---|---|
| 1. plan | Mount plan and winning FAF item per path, per requested version (`legacy::mount`). |
| 2. hash | Content hash of every distinct overlay item, reading each zip once. |
| 3. jobs | Per version the entries retail does not already provide on *every* edition; one job per distinct (path, content), remembering the previous content of the same path. |
| 4. recipes | Parallel. Overlay: `copy` for editions that hold the content, otherwise one `zstd-patch` (or `zstd`) per distinct dictionary, plus a smaller variant that also uses the previous content. Exe: `bsdiff` from each distinct retail exe for anchor builds, and from the previous build. Every candidate passes the compliance gate. |
| 5. coverage | Every edition must be able to build every content from its own retail alone (exe through its chain). Otherwise publish fails (or reports, with `--allow-leak-violations`). |
| 6. manifests and index | Manifests with aux nodes for the exe chain; packed and delta blobs for every version (reused when unchanged); the index, signed by the release key after checking it is delegated in `keys.json`. |

**Compliance gate** (`publish::gate`, using `leak`). The retail window index samples 64-byte windows
of all retail content of all editions. For each candidate recipe, the gate counts retail bytes in the
target that the recipe's own sources (its decoder dictionary) do not contain: what the blob would
have to carry. Recipes over the budget (`--max-leak`, `--max-leak-exe`) are dropped. Before judging,
*dictionary repair* adds the edition's retail files that contain the uncovered windows to the sources,
so derived files patch against everything they came from. The measurement is a lower bound (sampling).

**Exe chain.** Only the first build in a run (or every N-th, `--exe-anchor-every`) gets retail
anchors; later builds are bsdiff patches from the previous build. This keeps retail bytes in the
repository to a few anchors.

**Publishing again** is incremental: blobs are content-addressed (existing ones are not rewritten),
the index lists every manifest in the repository, its sequence always increases, and packed/delta
blobs are reused when the manifests involved did not change. All writes are atomic (temp file +
rename). `push` uploads blobs first, then manifests and `keys.json`, and `index.json` last, so a
reader never sees an index whose files are missing.

## 6. Client: `install`

`install` (`src/client/`) needs only the repository, the player's retail install, a work directory
and the root public key.

```
lock work dir ─► retail index ─► verify keys.json + index.json ─► get manifest ─► validate
   ─► for each distinct content: store hit? else resolve cheapest recipe chain ─► build ─► store
   ─► build tree (links + mounts.json) ─► clean up (trees, store)
```

1. **Lock** `<work>/.lock` (one install at a time per work dir).
2. **Retail index**: inventory of the player's install (every loose file and archive entry with its
   hash), cached; rescanned if the work dir is used with another install.
3. **Index**: `keys.json` must be signed by the root key, `index.json` by a key it delegates; repo
   ids match, neither expired, sequence not lower than the highest seen (`trust.json`).
4. **Manifest** (`client::manifest`): from the held copy (reinstall), else by applying the delta chain
   to the newest held manifest if cheaper than the packed one, else packed, else plain. Every step is
   checked against the signed hash and size.
5. **Resolve and build** (`client::resolver`): contents are graph nodes; a source is free if held
   (retail or store). For each content it picks the recipe with the smallest total download over all
   chains (memoised, cycle-safe), builds intermediate contents in memory, and checks every blob and
   every result by hash. If no recipe is usable it stops ("verify your game files"); derived
   content is never downloaded in full.
6. **Store** the result atomically under its hash (`client::store`). Store hits are re-hashed before
   use; damaged files are rebuilt.
7. **Tree** (`client::trees`): `trees/<v>/` gets hard links (copies where links fail) to the store, then
   `mounts.json` is written *last*: retail archives to mount, and the content hashes the tree uses.
8. **Clean-up**: remove incomplete trees; keep the `--keep-trees` most recently installed; evict
   store contents no remaining tree references (least recently used first) down to `--cache-mb`; if
   still over, remove whole trees (oldest first, never the current one) and evict again.

**Work directory**

```
.lock                       held during an install
retail_index.jsonl (.root)  inventory of the retail install (and which install it is)
trust.json                  highest index sequence seen, per repo id
manifests/<v>.json          the 8 most recently used verified manifests (bases for deltas)
store/<sha256 hex>          every built content, uncompressed, named by hash
trees/<v>/...               overlay of version v: links into the store
trees/<v>/mounts.json       {version, overlay, retail_root, retail_archives, contents}
trees/.del-*                trees being removed (retried if a removal failed)
```

The store keeps final files only: downloaded blobs and intermediate exe builds are discarded after
use, because a patch builds exactly one result and that result is what later patches start from.

## 7. Trust and integrity

```
root public key (shipped with the client)
  └─ keys.json      signature (root) ─────────► allowed release keys, repo id, expiry
       └─ index.json  signature (release key) ─► per version: manifest sha256/size, packed, delta
            └─ manifest  sha256 ───────────────► per node: content hash, recipes, blob hash + size
                 └─ blob  sha256 ──────────────► decoded with held sources ─► result sha256
```

- Every byte the client acts on is checked against something signed before use; the transport and
  any mirror are untrusted.
- Every download has a size cap from that chain (blob: its `blob_size`; manifests: their signed
  sizes; `keys.json`/`index.json`: 16 MiB). Oversize responses fail at once and are not retried.
- Retail reads are hash-checked against the client's index, so a changed install cannot put wrong
  content into the store.
- Rollback: a client refuses an index older than one it has seen; expiry bounds how long a stale
  index is accepted.
- Limits: a stolen release key can sign until the root re-delegates; there is no revocation list or
  root rotation yet; the root public key must ship with the client.

## 8. Invariants

Rules the code keeps; changes must not break them (most are covered by tests, section 10):

1. Nothing published carries more retail bytes than the gate's budget; every edition can build every
   content from its own retail alone.
2. The client never modifies the retail install and never downloads derived content in full.
3. Nothing is used before it is verified: signatures, manifest hash, blob hash, result hash, retail
   hash, store hash.
4. A manifest cannot make the client write outside its tree (validated paths), even with `--insecure`.
5. All files are written atomically; an interrupted publish or install leaves no truncated file under
   a final name.
6. A tree never references content the store no longer has: trees are removed whole, store files only
   when no tree references them; the current version is never removed.
7. Publishing is deterministic and idempotent: the same versions give the same manifests and blobs.
8. Version resolution has no ties: one CSV row per (fileId, version), the highest row id wins.

## 9. Code map

```
src/
  main.rs          CLI only: arguments, shared argument groups, dispatch
  lib.rs           module map
  util.rs          hashes, path checks, atomic writes, zip reads
  codec.rs         zstd (with prefix) and bsdiff, both directions
  leak.rs          retail window index (compliance measurement)
  legacy/          inputs: history (CSV rows, parts, classification), retail (inventories,
                   RetailIndex), mount (version resolution, mount plan), derived (derived sources)
  repo/            format (manifest, recipes, validation), sign (keys, index, trust),
                   transport (directory, HTTP, S3 with SigV4; size-capped gets)
  publish/         mod (stages 1-5), gate, index (stage 6: packing, signing), push
  client/          mod (install), manifest (fetch + delta chains), resolver, store, trees
  verify.rs        installed tree vs. reference built from the legacy zips (development)
  analysis/        measurement commands (phases 1-3); not needed by publish or install
```

Dependencies point one way: `util`, `codec` ← `legacy`, `repo`, `leak` ← `publish`, `client` ←
`verify`. The client uses only `legacy::retail` (indexing the player's own install), never the FAF
history: a client needs no legacy files. `publish` and `client` do not depend on each other; they
share only `repo::format` and `repo::sign`. `analysis` depends on the shared layers only.

## 10. Testing

| Level | Where | What |
|---|---|---|
| Unit | next to the code | hashes, paths, codecs, window sampling, CSV rows and version resolution, whitelists, manifest validation, resolver, store, signing, SigV4, manifest cache |
| End to end | `tests/e2e.rs` | publish → install → verify on a synthetic two-edition game (`tests/common/mod.rs`): updates, fresh installs through the exe chain, manifest deltas, signature attacks, damage and hostile input, the gate, push and HTTP, store limits, the CLI binary |
| S3 | `tests/s3.rs` | push and install through a mock S3 that re-checks every SigV4 signature |
| Analyses | `tests/analysis_smoke.rs` | every measurement command runs on the synthetic game |
| Real data | `scripts/e2e-real.sh` | signed publish and install + verify on the real Steam and GOG installs |

The synthetic game is generated noise, so tests contain no retail content and run anywhere in a few
seconds. Keep it covering every recipe kind when adding features.

## 11. Not built yet

- **Launching the game.** Nothing mounts a tree yet: a generated init file that mounts `trees/<v>`
  and the listed retail archives, the FAF files outside the mod parts (`init_faf.lua`, DLLs), and a
  launcher. `verify` proves the engine-visible file set; no game has been started from a tree.
- **Product integration.** The FAF client is Java; this is a Rust CLI and library. Open: call the
  binary, bind the library, or reimplement the client against the repository format (section 4).
- **Further transfer savings.** Reverse manifest deltas for replays, skip deltas for clients far
  behind, previous-version chains for overlay files (only the exe has chains today), stored exe
  checkpoints to shorten fresh installs (1.3 GB peak memory over the full history).
- **Key management.** Revocation, root rotation, threshold signatures.
