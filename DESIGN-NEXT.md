# BiReUS Next — Design Notes & Test Plan

Outcome of a design discussion (2026-11-03) on replacing BiReUS with a faster, more robust
patching system for FAForever. This document is meant to be self-contained: it is the
starting point for building a measurement test field on a machine that has all retail
installations available.

---

## 1. Problem recap

FAF needs to bring a player's Forged Alliance installation to an exact FAF version
(including old versions, for replays) **without ever distributing copyrighted original
game content**.

BiReUS (this repo) tried to do this with repository-wide bsdiff patches between versions.
It failed in practice for two reasons:

1. **Version coupling.** Patches were "apply onto version N". When the fa repo
   retroactively copied *more* original files into a later version, assumptions about
   the base broke. Any design based on version-to-version patch chains has this problem.
2. **IO amplification.** Multi-level unzip of nested archives to temp folders, diffing,
   and re-zipping meant every byte was written several times. On slow notebooks that was
   more expensive than downloading the full files. Python made it worse, but the data
   flow was the root cause.

## 2. Hard requirements

- **Never download copyrighted material.** Any file containing original content may only
  be delivered as a binary patch from content the client already legally has (a retail
  baseline file, or a version the client already has locally).
- Support **multiple retail baselines** (Steam, GOG, retail CD + patch 3599, possibly
  localized CD versions).
- Reach **any** FAF version from **any** client state (fresh install, N versions behind,
  replay of an old version).
- Minimal client IO: no temp-folder unpacking, no recompression of unchanged data.
- Tolerate the fa repo copying more original files into later versions after the fact.

## 3. Existing solutions (survey)

No existing tool covers the full combination of: external read-only baseline (incl.
entries inside `.scd` archives) + "never a full download for derived files" + per-file
patch path selection with keyframes. Relevant building blocks / inspiration:

| Tool | Matches | Missing |
|---|---|---|
| **OSTree** static deltas | Closest conceptually: content-addressed objects, per-commit manifests, per-object bsdiff deltas, from-scratch deltas | Linux OS trees, no zip-entry baseline, no "no full objects" guarantee |
| **butler / wharf** (itch.io) | Per-file game patching on Windows; client computes cheapest patch chain vs. full download | Baseline = previous build only; full-download fallback |
| **desync / casync / bita** | Arbitrary local files as seed | Chunk-based: changed chunks are downloaded raw incl. surrounding original bytes → violates copyright rule |
| **zsync** | Client-side rsync with local seed over static HTTP | Same chunk problem, weak with compressed data |
| **Google archive-patcher** | Diffs zip contents uncompressed | Requires byte-identical recompression (fragile) |
| **Git** (thin packs) | Content-addressed objects, bounded delta chains. Clients could build the baseline commit locally with identical SHA and fetch FAF on top | Git decides delta vs. full object itself → copyright rule not enforceable; git on Windows clients |
| **zstd `--patch-from`**, **HDiffPatch**, **bsdiff**, **Courgette/Zucchini** | Patch engines | — (use as libraries) |

**Conclusion:** build a thin custom layer; reuse proven patch engines and hash libraries.

## 4. Design

### 4.1 Core model

- The unit is a **single file** (or a single entry inside a retail `.scd`), identified by
  the **content hash of its uncompressed bytes**.
- A **version is a manifest**: `path → content hash` for the whole virtual game tree
  (in practice: only the paths that differ from the baseline, plus a baseline reference).
- **No patch chains between versions.** Unchanged files have the same hash in every
  version and are never transferred or stored twice.
- `.nx2` containers are dropped entirely. We reason about all files of the binary worktree.

### 4.2 File classes

Every file in a manifest is classified by the server:

| Class | Delivery |
|---|---|
| **Identical to a baseline entry** | Never transferred; taken from the local retail install |
| **Derived from original content** (modified, or copied to a new path and modified) | **Always a binary patch** from a baseline entry or a locally present blob |
| **FAF-authored** (no original content) | Full download (`raw`/`zstd`), no source |

Classification is not only by path: a server-side **similarity / compliance check**
(see 4.7) detects original content in files at new paths.

### 4.3 Recipes

Each manifest entry lists one or more recipes; the client picks the cheapest one whose
sources it has, then verifies the result hash. On mismatch, try the next recipe; never
fall back to a full download of derived content.

```json
{
  "path": "lua/sim/Unit.lua",
  "hash": "sha256:9f2c…",
  "size": 184213,
  "recipes": [
    { "codec": "zstd-patch", "sources": ["sha256:<baseline entry>"], "patch": "sha256:a71e…", "patch_size": 3120 },
    { "codec": "zstd-patch", "sources": ["sha256:<keyframe blob>"],  "patch": "sha256:0be9…", "patch_size": 410 },
    { "codec": "zstd-patch", "sources": ["sha256:<previous blob>"],  "patch": "sha256:7c11…", "patch_size": 210 }
  ]
}
```

- `codec`: enum (`raw`, `zstd`, `zstd-patch`, `bsdiff`, `hdiff`, …). The client refuses
  manifests using unknown codecs; manifest carries `min_client_version`.
- `sources`: **ordered list of content hashes** (not edition/path references!). Multiple
  sources = concatenated dictionary for files merged from several originals.
- `patch_size`: lets the client choose the cheapest path.
- Optional codec params (e.g. zstd window log for `--long`).
- Hash identifiers are prefixed with the algorithm (`sha256:` / `blake3:`) so the
  algorithm can change later. SHA-256 is fine and dependency-free in Java; BLAKE3 is
  faster. CRC32 (from zip central directories) is only used as a cheap pre-filter.

### 4.4 Codec choice

- The server tries all candidate codecs per file and keeps the smallest patch — no
  file-type rules needed unless generation becomes too slow.
- Expectation: **zstd `--patch-from`** wins on Lua/text (fast, low memory, similar ratio
  to bsdiff); **bsdiff / Courgette-style** wins on executables/DLLs.
- zstd notes: source must fit in the match window (`--long=N` for sources > ~128 MB,
  decoder needs the same setting); source must match byte-exactly (guaranteed by hashing).

### 4.5 Keyframes (replacement for BiReUS intermediate baselines)

Problem: a frequently changing file drifts far from the original; baseline→current patches
grow, prev→current patches only help clients on the previous version.

- A **keyframe** is just a normal blob version marked as a preferred patch source.
- For each new version of a derived file, the server generates patches from:
  1. the baseline original (if derived),
  2. the previous release's version,
  3. the latest keyframe.
- Keyframe itself has a baseline→keyframe recipe → fresh client needs **≤ 2 hops**.
- New keyframe when keyframe→current patch exceeds a threshold (e.g. 30 % of file size;
  to be tuned in the test field).
- Client recipe resolution = tiny shortest-path search over recipes, depth-limited (2–3).

A big file changed once and then kept unchanged has the same hash forever → stored and
transferred exactly once.

### 4.6 Multiple baselines

- Server keeps a **baseline table per known edition** (Steam, GOG, CD+3599, localized CDs).
- Sources are content hashes, so the client does not need to know its edition: it indexes
  whatever it finds (`hash → local archive + entry`). Any edition containing that hash
  satisfies the recipe.
- Where editions differ for a source file, the server generates **one extra recipe per
  distinct source version**.
- Client computes its overlay from **what its own mounts actually provide**: for each
  manifest path, if the local retail archives don't provide that path with that hash, the
  file goes into the overlay. Unknown/corrupt installs are handled automatically; a missing
  source hash yields a precise "verify your game files" error.
- **Edge case:** if FAF's target is based on edition A's original and edition B differs, a
  B→target patch may have to contain A-only original bytes → fails the compliance check.
  This must be detected at publish time (not at client time) and resolved by either basing
  the FAF file on shared content or declaring that edition unsupported for that file.
- The executable is the most likely file to differ (DRM / Steam wrapper). Check how FAF
  currently handles it before designing around it.

### 4.7 Compliance check (publish gate)

A patch is only clean if its **literal bytes** (not the references into the source) contain
no original content.

1. Index all baseline content of all editions once (rolling hashes; winnowing to keep the
   index small).
2. For every patch and every FAF-authored blob, scan literals for runs of baseline content
   longer than a threshold (e.g. 64 bytes).
3. On hit: fix classification / add missing source to the dictionary, or block the release.

This also catches the old BiReUS failure mode (original files silently copied into the
repo) automatically.

### 4.8 Client layout

- Retail `.scd` archives are **mounted in place, read-only** — never copied or unpacked.
- FAF **overlay** (only paths differing from the local retail content) mounted with higher
  priority via a generated `init_*.lua`.
- Local **content-addressed blob store**; each version's overlay is a directory of
  **hardlinks** into it (NTFS supports hardlinks) → switching versions / replay versions
  writes no file content.
- Source entries inside `.scd` archives are inflated **in memory, one entry at a time**,
  only when needed as patch source.
- Change detection on retail archives is nearly free: zip central directories contain
  CRC32 + sizes for every entry.

Update IO ≈ fetch manifest + diff against local index + download missing patches/blobs +
apply + hardlink.

### 4.9 Server

- Static files only (CDN-friendly, immutable, content-addressed): blobs, patches,
  manifests. No patch-on-request server, no queue.
- Publishing = classify → generate patches (+ keyframes) → compliance check → upload new
  objects + manifest.
- Manifests: store only the overlay part, and/or serve them as zstd patches against the
  previous manifest (consecutive manifests are nearly identical).
- Manifests could be derived from git trees of the fa repo, but the **shipped** files are
  the source of truth.

### 4.10 Storage estimate (to be verified)

| Part | Expectation |
|---|---|
| Public: FAF-authored blobs | ~ size of fa repo history, zstd-compressed (hundreds of MB) |
| Public: patches | small, ~ size of changes, + keyframes |
| Public: manifests | KB per version if stored as overlay-only / delta-encoded |
| Private: baseline copies | one full gamedata set + differing files per extra edition (few GB, static) |
| Private: compliance index | fraction of baseline size, rebuildable |

Quick upper bound from the fa repo:

```sh
git rev-list --objects --all \
  | git cat-file --batch-check='%(objecttype) %(objectsize)' \
  | awk '$1=="blob"{s+=$2} END{print s/1024/1024 " MB"}'
```

### 4.11 Things to verify

1. **Mount precedence:** does a higher-priority overlay override *individual files* inside
   a retail `.scd`?
2. **Deletions:** an overlay cannot hide a file. Needed? If yes: engine-side whiteout
   (FAF already patches the exe) or don't mount that `.scd` and materialize what's needed.
3. **Loose-file load time:** engine opening thousands of loose files vs. one archive. If
   slow, materialize the overlay as one uncompressed zip per version (raw-copy build).
4. **`mount_dir` on directories** works as assumed.
5. **Edition differences:** how many files really differ between Steam / GOG / CD+3599 /
   localized versions.

### 4.12 Decisions and results from the test field (Nov 2026)

Measured numbers: `out/*_report.txt`, memory notes in the repo history (commits dd62798..a950367).

**Graph model.** Every file content is a node (hash). An edge says `target = sources + patch`
(4.3). Roots are the client's retail files; they are never distributed. The client takes the
cheapest path from whatever it holds: retail, its installed version, or anything reconstructed
locally. Chains of previous-version patches need no extra server storage. Measured gain over
fixed recipes is small for the overlay (1-2 MB per update), because cost is dominated by
genuinely new FAF content (textures). Reverse edges (latest -> older version) for replays
are not yet modelled.

**Client layout.** The retail install is never modified. Everything generated lives in a
separate work directory, with a size-limited cache (least recently used evicted first;
configurable size). Reconstructed intermediates (old versions, keyframes, anchors) are
cacheable because they are cheap to rebuild and costly to download.

**Keyframes.** No measurable gain for overlay files (T = 20/30/50 %): drop for the overlay.
Keep the mechanism only if later data (e.g. a freshly compiled exe) shows drift.

**Age tiers** (overlay, latest = 3840): update from <= 1 year old costs <= ~14 MB, replay of any
version from a current client costs 5-15 MB, update from >= 2 years old costs 270-450 MB (fresh
install 466 MB). That satisfies "older = larger download acceptable".

**Executable.** zstd patch-from is useless for exes; use bsdiff (about 0.6 MB from the edition
exe, 0-4 KB per previous-build hop). Legacy exes: one anchor per edition + the previous-build
chain, not 195 independent retail patches. The future clean-source exe only matches the newest
state and does not replace legacy exes; it is a new root with no retail dependency.

**Leak budget instead of zero tolerance.** The anchors carry about 338 KB (Steam client) /
518 KB (GOG client) of retail code (.text) that exists only in the other edition's exe
(`out/exeleak_report.txt`); the client's other files could source only about 48 / 8 KB. Owner
position: a patch with excerpts is not the whole copyrighted work. Policy: the compliance check
(4.7) reports literal bytes per patch against a configured budget; overlay patches are at
most ~391 B, only the exe anchors use the exception. Needs sign-off by FAF counsel before
release. Option kept open: drop legacy exes and run old replays on the newest exe.

**Mount order (checked against init_faf*.lua).** Engine: FAF parts mounted first, sorted by
name (effects, env, etc, loc, lua, meshes, modules, projectiles, schook, textures, units), first
mounted wins, only whitelisted parts are mounted. No path conflict between mounted parts has
different content, so the highest-fileId rule gives the same result. The ~600 "conflicts" per
version were all against stale `faforever.faf` (v3634, never mounted). Parts never mounted in
newer versions (`faforever.faf` always, `modules.nx2` and `schook.nx2` from ~3750) contribute
paths the game never sees: 287 paths / 10.8 MB non-identical at 3840 (max 20.6 MB). Drop them
from manifests. `out/mountcheck.csv`. Retail `lua.scd`, `moholua.scd`, `mohodata.scd`,
`schook.scd` are no longer mounted either (content embedded in `lua.nx2`): the client's generated
tree must provide the identical entries of those parts itself (copy/link from retail) and must not
expose retail-only files FAF dropped (design item 4.11-2, not yet quantified).

**GOG baseline.** Only 139 distinct overlay contents use one of the 6 edition-specific UI files
as a source; patches total 3.05 MB for both editions (max difference 227 B). Overlay patching is
edition-neutral. `out/editiondiff_report.txt`.

**Reverse patches for replays.** One patch per consecutive content pair, from the newer to the
older (11 MB extra storage). Replay of an old version from a current client: 15 -> 11 MB
(1 year back: 12.5 -> 9 MB). `out/keyframes_report.txt`.

**Compliance on final dictionaries.** Residual retail bytes after subtracting each content's
dictionary (same-path source + derived extra sources), window-level lower bound:
67 MB naive -> 2.4 MB over all 36k contents, 1.3 MB / 2,539 contents in the latest manifest; only
3 files above 64 KB (max 236 KB, one DDS). Not yet the literals of real patches: zstd does not
expose its sequences, so exact literals need a bsdiff stream parse or zstd sequence API.
`out/final_leak_report.txt`.

**Hiding (quantified, `out/hiding_report.txt`).** Before version 3738 every retail archive is
mounted. From 3738 on, `editor.scd`, `lua.scd`, `mohodata.scd` and `schook.scd` are not mounted
(531 entries, 62.6 MB). 456 of those entries are provided anyway by FAF parts or other mounted
archives. Only 75 retail entries are lost to the game: 62 editor entries (brushes/filters/raw,
54.9 MB, map editor, marked unused in init), 8 `schook.scd` hooks, and 5 small `lua.scd` files
(`ai/strategy-test.lua`, `sim/strategybuilder.lua`, `sim/strategymanager.lua`,
`ui/dialogs/createunitfilters.lua`, `ui/game/layouts/chat_layout.lua`). Checked against the shipped
`lua.3840.nx2` (the `~/faf/fa` clone ends at Dec 2020, v1.5.3634, so it only gives history): the
5 files are dead code. Nothing imports them; the only `import()` of a lost file is
`SkirmishStrategyList.lua` -> `strategy-test.lua`, and nothing imports `SkirmishStrategyList.lua`.
`StrategyBuilder.lua` / `StrategyManager.lua` still existed in fa `develop` in 2020 and were
removed later; the others never existed there. So hiding needs no whiteout mechanism. Rule: the manifest carries the set of mounted retail archives per version
(a short list), and the client builds its tree from that set plus the overlay.

**Still open.** Exact patch literals; HDiffPatch comparison; DDS compression of the new
textures; retail-only files the engine no longer mounts (hiding).

### 4.13 Prototype (one CLI: `publish`, `install`, `verify`)

`publish --versions 3830,3838,3840` writes a static repository (`manifests/<v>.json`,
`blobs/<sha256>`): per version the overlay entries (path, hash, size, recipes) and the list of
mounted retail archives. Mount order and whitelists are taken from the version's `init_faf`, parts
the engine never mounts are dropped, retail-identical entries are omitted per edition, recipes
are `zstd` (FAF-authored), `zstd-patch` (retail sources as dictionary, optional previous version),
`bsdiff` (exe: one per distinct retail exe, plus previous build) and `copy` (content already in
retail at another path). `install --retail <root> --work <dir> --version V` indexes the retail
install once, picks the cheapest recipe whose sources it holds, verifies blob and result
hashes, fills a content store and hard-links a tree per version (`trees/V/`, `mounts.json`).
It never modifies retail and never falls back to a full download of derived content (error:
"verify your game files"). Cache: least recently used store content that the current version does
not use is evicted above `--cache-mb` (default 3 GB since the review; one version needs ~1.7 GB, the
full history ~5 GB). Clean-up (`src/client/trees.rs`): each tree's `mounts.json`, written last, lists
the content hashes it uses, so references are explicit (no reliance on hard-link counts, works on
Windows and with copies). Store contents no remaining tree references are evicted first; if the store
is still over the limit, whole trees are removed, oldest first and never the current one. A tree is
renamed away before deletion, so a tree the game holds open stays complete with its references. `verify` rebuilds the engine-visible file set straight from
the legacy zips and compares every path's hash, plus the exe.

Results (`out/proto_*.txt`; Steam and GOG installs, versions 3689..3840): every checked version
is byte-identical to the reference (27,456 engine-visible paths at 3840, 0 wrong, 0 missing, 0
extra, exe identical). Fresh 3830: 478 MB, 3.8 s; update 3830 -> 3840: 16.6 MB (level 10, incl.
exe); fresh 3720: 77 MB. Corrupt blobs and a missing retail source are rejected. Not done:
multi-hop chains in the client, keyframes, the compliance gate on literals,
non-FAF-part files (init_faf.lua, dlls). (Cache locking: done, see the review notes below.)

Full history (`out/proto_publish_all.txt`, `out/verify_all_{steam,gog}.txt`): all 197 versions with
rows, 3608..3840, published into one repository (1,002 MB of blobs) and installed in ascending
order on both editions. Every version verifies byte-identical (197/197 on Steam, 197/197 on GOG,
exe identical each time). Walking all 197 versions in sequence downloads 661 MB in total on Steam,
less than one fresh 3840 (478 MB) plus the intermediate steps would suggest only because patches
are small; the unlimited content store ends at 5.0 GB. Caveat: `verify` shares `plan()` with
`publish`, so a wrong mount-order assumption would not show up here (that is what `mount-check`
covers). Versions without a row equal the previous version, and version 1 (pre-3608) is not covered.

Compliance gate in `publish` (`--max-leak`, `--max-leak-exe`, `--leak-mdiv`, `--no-leak-gate`,
`--allow-leak-violations`, `--leak-report`): for every recipe it measures the retail bytes (any
edition's retail) found in the target that the recipe's own sources do not contain, with the sampled
rolling-hash windows of `compliance` (lower bound, runs of about 200 B or more). Recipes over budget
are not published; publish fails if an edition is left with no recipe it can use with its own retail
alone. Over-budget overlay recipes first get a dictionary repair (add the retail files that contain
the uncovered windows, up to 8 rounds). Writing the gate found a real prototype bug: extra retail
sources that are loose files (e.g. `bin/MohoEngine.dll`) were never put into dictionaries, which
had left 20 specteam/albedo textures leaking 0.1-3.2 MB each; fixed, now matches `final-check`.
Result for all 197 versions (`out/leak_gate_all.csv`, `out/proto_publish_all_gated.txt`):
overlay 6,285 recipes with leak > 0, only 2 >= 64 KB (max 120 KB, total 2.4 MB); exe 393 recipes,
388 of them are the per-build retail anchors with 185-330 KB each (95 MB summed over the repo),
the 5 previous-build patches leak <= 313 B. At the default 64 KB overlay budget one recipe fails
(`units/urb2303/urb2303_specteam.dds`, Steam only, 103 KB); Steam installs then fail from 3759 on with
"no usable recipe", which is the gate working as intended. The default budget is a policy
placeholder to be set with counsel; with 128 KiB all 197 versions verify byte-identical on both
editions. Open point: `publish` emits a retail-anchor exe recipe for EVERY build (388 x ~250 KB of
retail literals); the design wants one anchor per edition and a previous-build chain, which needs
multi-hop chains in the client (not done), so the leak in the repository is far higher than the
design intends. Hard disk note: the verify loops exhausted inodes (6.06 M) with many hard-linked
trees; `install` keeps one tree per version by design, so a client should prune old trees. (Done:
`--keep-trees N`, default 3, keeps the trees of the N most recently installed versions; a pruned
tree is rebuilt from the store without downloads. Held manifests are likewise kept by most recent
use, so a replay of an old version keeps its manifest.)

Multi-hop chains (client `Resolver` in `src/client/resolver.rs`): the client treats contents as nodes of a
recipe graph. A source is free if the client holds it (retail or store); otherwise it has to be built
by its own recipe. It computes the cheapest download over all chains (memoised, cycle-safe), builds
intermediate contents in memory only and stores just the final content, so a 197-build exe chain does
not fill the store. The manifest carries the intermediate nodes as `aux` (currently only the exe
chain; overlay recipes still use retail or already-stored sources only). `publish --exe-anchor-every N`
controls the retail-anchor exe recipes: 0 (default) = only for the first published build, every later
build is a bsdiff from the previous build (0-5 KB); 1 = every build is an anchor (old behaviour).
Effect on the repository (all 197 versions): exe recipes with retail leak 393 -> 7 (2 anchors, 5 tiny
chain patches), total exe leak 95.3 MB -> 0.5 MB, repository 1,011 MB -> 779 MB. Tests: the
incremental walk through all 197 versions verifies byte-identical on Steam and GOG (197/197 each,
660 MB downloaded in total, same as before); a fresh install of 3840 has to walk the whole chain
(193 intermediate hops): 483 MB, 10 s, 1.3 GB peak memory, byte-identical on both editions
(`out/chain_fresh.txt`, `out/verify_chain_*.txt`, `out/leak_gate_chainall.csv`). Cost of long chains is
CPU only (one bsdiff apply of a 12 MB exe per hop); skip patches or periodic anchors
(`--exe-anchor-every K`) would shorten it, not needed so far. The gate's "standalone recipe" check
is chain-aware for the exe. Not done: chains for overlay content (e.g. previous-version patches
whose previous content the client does not hold), parallel duplicate work when an entry's source is
another entry that is not stored yet.

Signing (`src/repo/sign.rs`, Ed25519): two levels. A root key (offline; its public key is given to the
client with `--pubkey`) signs `keys.json`, the list of release public keys that may sign, with repo
id and expiry (`delegate`). A release key signs `index.json`: repo id, sequence (unix seconds at
publish), issued/expires, and the SHA-256 and size of every published manifest (`publish --sign-key`;
`--index-valid-days`, default 30; publish merges earlier versions into the index). Manifests need no
signature of their own (their hash is in the signed index) and blobs none (hashes in the manifest).
Both files are envelopes `{payload, key?, sig}` where `payload` is the exact signed JSON text, so no
canonicalisation is involved. `install` requires `--pubkey` (or an explicit `--insecure`) and
refuses: bad signatures, release keys the root has not delegated, expired keys.json or index.json,
a repo id that differs between the two, a sequence lower than the highest this client saw
(`<work>/trust.json`), a manifest whose hash or size differs from the index, and a manifest whose
version differs from the one requested. `keygen` writes `<out>.key` (mode 0600) and `<out>.pub`.
`push` uploads keys.json before index.json. Tests: `out/signing_tests.txt` (9 attack scenarios, all
rejected as intended) and the full history signed and verified on both editions. Limits, as designed:
a stolen release key can sign anything until the root re-delegates without it (the client does not
yet have a revocation list beyond keys.json expiry and replacement); a client that never saw a newer
index cannot detect rollback, only the expiry limits it; the root public key is the trust anchor and
must ship with the client; a compromised publisher is out of scope. Not done: root key rotation
(a new root needs a new client), threshold signatures, signing of the legacy unsigned `--insecure`
path.

Transport (`src/repo/transport.rs`): `--repo` on `install` accepts a directory, `http(s)://host/base` or
`s3://bucket/prefix` (with `--s3-endpoint` / `$AWS_ENDPOINT_URL`, path-style URLs, so MinIO, R2,
Ceph etc. work). A repository is read with only GET of `index.json`, `manifests/<v>.json` and
`blobs/<hex>`, so any static host or CDN works. S3 requests are signed with AWS Signature V4 when
`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (and optional `AWS_SESSION_TOKEN`) are set, otherwise
anonymous (public bucket). Retries with backoff on network errors, 429 and 5xx; one pooled agent
for the parallel downloads; blob and result hashes are still checked, so a CDN or bucket is not
trusted for integrity. `push --from <dir> --to s3://...` uploads blobs first (skipping existing),
then manifests, then `index.json`. Tested: SigV4 against the AWS documentation test vector; push
and install through an independent SigV4-verifying mock S3 (wrong secret and anonymous access are
rejected; now a permanent test, `tests/s3.rs`); install through `python -m http.server`. Fresh 3830 over HTTP: 478 MB, 6.2 s on
localhost, update 3830 -> 3840: 16.6 MB, 1.6 s; both editions verify byte-identical. Not tested
against real AWS. Manifests (including the mount list) are covered by the signed index (hash and
size per version).

Manifest transfer (`src/publish/index.rs`, `src/client/manifest.rs`): a manifest is 3.6-4.0 MB of JSON
(10.6-10.8k entries), which dominated small updates (3838 -> 3840 needed 0.01 MB of content but the
whole manifest). The signed index now also lists, per version, the manifest as a zstd-19 blob
(`packed`, 0.9-1.0 MB) and as a zstd patch against the previous published version's manifest
(`delta`: 3838 -> 3840 12 KB, 3830 -> 3838 0.14 MB). The client keeps its last 8 verified manifests
and walks the delta chain from the newest one it holds; each step is verified against the signed
hash, a held manifest that no longer matches is ignored. Real data (Steam and GOG): update
3838 -> 3840 downloads 0.01 MB of manifest + 0.01 MB of content (was 4.0 + 0.01 MB); fresh installs
0.9-1.0 MB of manifest (was 3.7-4.0 MB). Publish reuses packed/delta blobs of unchanged manifests.
Downgrades (replays of older versions) use the packed manifest; there are no reverse deltas.

Download caps: every fetch states the most it accepts (blob: the recipe's signed `blob_size`;
packed/delta/plain manifest: the signed size; keys.json / index.json: 16 MiB). Larger responses fail
at once with a typed error, by Content-Length or while reading, and are not retried, so a hostile
mirror cannot make the client buffer arbitrary amounts before the hash check.

Review (2026-11-08), fixes in the prototype:
- **Version 3832 was wrong in every earlier repository.** `updates_faf_files.csv` has two rows for
  fileId 18 / 3832: `projectiles_3832.nx2` (row 2657, not a zip) and `projectiles.3832.nx2`
  (row 2658). `current_rows` (then in `proto.rs`) kept the first on the tie, the broken part had no items and
  was dropped, so 3832 shipped **0 projectile entries** (`work/repo-chainall`, `work/repo-signed`).
  `verify` shares `plan()`, so the "197/197 byte-identical" result above did not catch it. Now
  `faf::read_rows` keeps the highest row id per (fileId, version) for every resolver, and `plan()`
  fails on a mounted part that is missing or not a zip. 3832 republished: 625 projectile
  entries, byte-identical on both editions.
- Client hardening: manifests are validated before use (hashes `sha256:<64 hex>`, entry paths
  relative without `..`, archive names without `/`, recipe shape per codec, size cap 1 GiB), so a
  bad manifest cannot write outside the tree, even with `--insecure`. Retail reads and store
  contents are hash-checked (a changed retail file or a damaged hard-linked tree file used to go
  into the store under the wrong hash); damaged store files are rebuilt. The retail index is
  rescanned when the work dir is used with a different retail root. An exclusive lock on
  `<work>/.lock` serialises installs; leftover temp files are removed; all writes are atomic.
- Resolver: path-dependent "unreachable" results (a cycle cut) were memoised and could make a
  reachable node look unbuildable later; they are no longer memoised (unit test).
- Signing: the index sequence is strictly increasing (`max(now, previous + 1)`; same-second
  publishes used to repeat it), the index lists every manifest in the repository (the unsigned one
  used to list only the last run), publish checks that the release key is delegated in `keys.json`
  under the same repo id, `verify_strict` is used, format fields are checked, and `trust.json`
  keeps the highest sequence per repo id.
- Publish: blobs and manifests are written atomically (a crash used to leave truncated blobs that
  later runs skipped as present); `push` skips temp files. Compliance index keeps one source per
  window and edition, so dictionary repair finds an edition's own file.

## 5. Test field (Rust)

Goal: measure every assumption above with real data before building the product.
All original content stays local; nothing is uploaded.

### Inputs (on the test machine)

- Steam installation path: `TODO`
- GOG installation path: `TODO`
- Retail CD + 3599 installation path (+ language): `TODO`
- All FAF released versions (shipped files per version, from archive or FAF API/content
  server): `TODO`
- Local clone of the fa repo: `TODO`
- Scratch dir with ~10–30 GB free: `TODO`

### Phase 1 — Baseline inventory

- Index every `.scd` entry and loose file of every edition: `path → hash, size, crc32`
  (hash of uncompressed content).
- **Output:** per-edition tables; diff between editions (which files differ, whether only
  packaging/compression differs).

### Phase 2 — FAF history

- Build a manifest for every FAF version from the shipped files.
- Classify every file: identical / derived / FAF-authored.
- **Output:** overlay size per version; per-file change frequency over time; list of
  "retroactive copies" (originals appearing in later versions).

### Phase 3 — Patch simulation

- For each derived file version: generate zstd-patch, HDiffPatch, bsdiff; record size,
  generation time, memory, apply time.
- Simulate keyframe thresholds (20 / 30 / 50 %).
- Run the compliance check against the union of all editions.
- **Output:**
  - total server storage + growth per release,
  - client download bytes for: fresh install, 1 version behind, 10 behind, replay of an
    old version, per edition,
  - list of files failing compliance for any edition.

### Phase 4 — Client prototype (only if Phase 3 numbers justify it)

- Overlay materialization (hardlinks), generated init file, mount test in the real game.
- Load time loose files vs. uncompressed zip.
- Decide client integration (Java in the FAF client vs. Rust CLI).

### Suggested crates

- `zip` (central directory reading, raw entry access), `flate2`
- `zstd` (with `zstd-safe` for `refPrefix` / patch-from)
- `hdiffpatch` bindings or FFI, `qbsdiff` / `bsdiff`
- `sha2` and/or `blake3`
- `rayon` (parallel hashing / patch generation), `walkdir`, `serde` + `serde_json`
- `clap` for the CLI
