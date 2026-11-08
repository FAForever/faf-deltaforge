# FAF Deltaforge — Design Notes & Test Plan

Outcome of a design discussion (2026-11-03) on replacing the version-to-version patching idea with a faster, more robust
patching system for FAForever, and what the test field and the prototype showed afterwards.
New to the topic? Read the background and glossary in [`README.md`](README.md) first.

**How to read this document.** Sections 1-3.11 are the original plan and reasoning (written before
any measurement). Sections 3.12-3.14 record what was measured and decided and **override the plan
where they differ**; the places that changed are marked "(changed, see ...)". Section 4 is the
measurement plan that was carried out; its status is noted there. How the finished prototype is
built is in [`ARCHITECTURE.md`](ARCHITECTURE.md). No existing tool covers the whole combination of
requirements below, so this builds a thin layer on proven building blocks; the survey behind that
conclusion is in Appendix A at the end.

---

## 1. Problem recap

FAF needs to bring a player's Forged Alliance installation to an exact FAF version
(including old versions, for replays) **without ever distributing copyrighted original
game content**.

*How it works today.* A FAF version is a set of files that overlay the retail game. Each logical
file (the exe, init scripts, and eleven mod parts such as `lua` or `textures`) has one row per
version in which it changed, in the server's version table; version N takes, per logical file,
the newest row <= N. Each part is a zip with a full snapshot of that part, and the game mounts
the zips of the wanted version. A changed part is therefore a new complete file, and the zips
contain retail-derived files as ordinary content. Players also need old versions, because a replay
only plays back on the exact version that recorded it.

The obvious improvement is repository-wide bsdiff patches between versions (a patch from every
existing version to each new one, applied recursively into zip files). The design discussion
found two reasons why that approach does not work for FAF:

1. **Version coupling.** Patches are "apply onto version N". If the fa repo
   retroactively copies *more* original files into a later version, assumptions about
   the base break. Any design based on version-to-version patch chains has this problem.
2. **IO amplification.** Multi-level unzip of nested archives to temp folders, diffing,
   and re-zipping means every byte is written several times. On slow notebooks that is
   more expensive than downloading the full files; the data flow, not the implementation
   language, is the root cause.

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
- Compatibility is tiered by age (decided 2026-11-04): the current version plus or minus about a
  year must stay small to download; the older a version, the larger a download is acceptable.
  There is no old-style patching system next to the new one.

## 3. Design

### 3.1 Core model

- The unit is a **single file** (or a single entry inside a retail `.scd`), identified by
  the **content hash of its uncompressed bytes**.
- A **version is a manifest**: `path → content hash` for the whole virtual game tree
  (in practice: only the paths that differ from the baseline, plus a baseline reference).
- **No patch chains between versions.** Unchanged files have the same hash in every
  version and are never transferred or stored twice.
- `.nx2` containers are dropped entirely. We reason about all files of the binary worktree.

### 3.2 File classes

Every file in a manifest is classified by the server:

| Class | Delivery |
|---|---|
| **Identical to a baseline entry** | Never transferred; taken from the local retail install |
| **Derived from original content** (modified, or copied to a new path and modified) | **Always a binary patch** from a baseline entry or a locally present blob |
| **FAF-authored** (no original content) | Full download (`raw`/`zstd`), no source |

Classification is not only by path: a server-side **similarity / compliance check**
(see 3.7) detects original content in files at new paths.

### 3.3 Recipes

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
  manifests using unknown codecs; manifest carries `min_client_version`. (Changed, see
  ARCHITECTURE.md section 3-4: the prototype has `copy`, `zstd`, `zstd-patch` and `bsdiff`; there
  is no `raw`, `hdiff` or `min_client_version`; a client skips recipes with unknown codecs and
  refuses an unknown manifest `format`. The JSON above is illustrative.)
- `sources`: **ordered list of content hashes** (not edition/path references!). Multiple
  sources = concatenated dictionary for files merged from several originals.
- `patch_size`: lets the client choose the cheapest path.
- Optional codec params (e.g. zstd window log for `--long`).
- Hash identifiers are prefixed with the algorithm (`sha256:` / `blake3:`) so the
  algorithm can change later. SHA-256 is fine and dependency-free in Java; BLAKE3 is
  faster. CRC32 (from zip central directories) is only used as a cheap pre-filter.

### 3.4 Codec choice

- The server tries all candidate codecs per file and keeps the smallest patch — no
  file-type rules needed unless generation becomes too slow.
- Expectation: **zstd `--patch-from`** wins on Lua/text (fast, low memory, similar ratio
  to bsdiff); **bsdiff / Courgette-style** wins on executables/DLLs.
- zstd notes: source must fit in the match window (`--long=N` for sources > ~128 MB,
  decoder needs the same setting); source must match byte-exactly (guaranteed by hashing).

### 3.5 Keyframes (intermediate baselines, so that patches stay small) (changed, see 3.12: dropped for overlay files)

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

### 3.6 Multiple baselines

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

### 3.7 Compliance check (publish gate)

A patch is only clean if its **literal bytes** (not the references into the source) contain
no original content.

1. Index all baseline content of all editions once (rolling hashes; winnowing to keep the
   index small).
2. For every patch and every FAF-authored blob, scan literals for runs of baseline content
   longer than a threshold (e.g. 64 bytes).
3. On hit: fix classification / add missing source to the dictionary, or block the release.

This also catches the failure mode of original files silently being copied into the
repository, automatically.

### 3.8 Client layout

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

Status: `install` builds the store and the trees (hard links) and writes `mounts.json`; the
generated init file and the launcher do not exist yet, so no game has been started from a tree
(ARCHITECTURE.md section 11).

### 3.9 Server

- Static files only (CDN-friendly, immutable, content-addressed): blobs, patches,
  manifests. No patch-on-request server, no queue.
- Publishing = classify → generate patches (+ keyframes) → compliance check → upload new
  objects + manifest.
- Manifests: store only the overlay part, and/or serve them as zstd patches against the
  previous manifest (consecutive manifests are nearly identical).
- Manifests could be derived from git trees of the fa repo, but the **shipped** files are
  the source of truth.

### 3.10 Storage estimate (to be verified)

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

### 3.11 Things to verify

Status: item 5 (edition differences) and the mount-order and deletion questions (items 1-2) were
answered by the test field, see 3.12 "Mount order", "GOG baseline" and "Hiding". Items 3-4 (load time
of many loose files, `mount_dir` on directories) are still untested because no game was launched.

1. **Mount precedence:** does a higher-priority overlay override *individual files* inside
   a retail `.scd`?
2. **Deletions:** an overlay cannot hide a file. Needed? If yes: engine-side whiteout
   (FAF already patches the exe) or don't mount that `.scd` and materialize what's needed.
3. **Loose-file load time:** engine opening thousands of loose files vs. one archive. If
   slow, materialize the overlay as one uncompressed zip per version (raw-copy build).
4. **`mount_dir` on directories** works as assumed.
5. **Edition differences:** how many files really differ between Steam / GOG / CD+3599 /
   localized versions.

### 3.12 Decisions and results from the test field (Nov 2026)

Measured numbers are in `out/*_report.txt` (committed; the commits dd62798..a950367 hold the measurement
phases).

**Graph model.** Every file content is a node (hash). An edge says `target = sources + patch`
(3.3). Roots are the client's retail files; they are never distributed. The client takes the
cheapest path from whatever it holds: retail, its installed version, or anything reconstructed
locally. Chains of previous-version patches need no extra server storage. Measured gain over
fixed recipes is small for the overlay (1-2 MB per update), because cost is dominated by
genuinely new FAF content (textures). Reverse edges (latest -> older version) for replays
are not modelled in `publish` (see "Reverse patches" below for the measurement).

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
(3.7) reports literal bytes per patch against a configured budget; overlay patches are at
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
expose retail-only files FAF dropped (design item 3.11-2, not yet quantified).

**GOG baseline.** Only 139 distinct overlay contents use one of the 6 edition-specific UI files
as a source; patches total 3.05 MB for both editions (max difference 227 B). Overlay patching is
edition-neutral. `out/editiondiff_report.txt`.

**Reverse patches for replays.** Measured only (`keyframes` command), not generated by `publish`: one
patch per consecutive content pair, from the newer to the older (11 MB extra storage). Replay of an old version from a current client: 15 -> 11 MB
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
`lua.3840.nx2` (the branches of the local `~/faf/fa` clone end in Dec 2020, so they only give history;
the numbered tags up to 3840 were fetched in Nov 2026, see 3.14): the
5 files are dead code. Nothing imports them; the only `import()` of a lost file is
`SkirmishStrategyList.lua` -> `strategy-test.lua`, and nothing imports `SkirmishStrategyList.lua`.
`StrategyBuilder.lua` / `StrategyManager.lua` still existed in fa `develop` in 2020 and were
removed later; the others never existed there. So hiding needs no whiteout mechanism.

Rule: the manifest carries the set of mounted retail archives per version
(a short list), and the client builds its tree from that set plus the overlay.

**Still open.** Exact patch literals; HDiffPatch comparison; DDS compression of the new
textures; retail-only files the engine no longer mounts (hiding).

### 3.13 Prototype: results

The design above is implemented as a working prototype (`publish`, `push`, `install`, `verify`,
signing, directory/HTTP/S3 transport). How it is built: [`ARCHITECTURE.md`](ARCHITECTURE.md). This
section keeps what it showed. Raw outputs: `out/proto_*.txt`, `out/verify_*`, `out/leak_gate_*.csv`.

**Correctness.** All 197 versions with rows (3608..3840) published into one repository and installed
in ascending order on Steam and GOG; every installed tree matched the engine-visible file set built
from the legacy zips (27,456 paths at 3840, exe identical). Caveat found later: `verify` shares the
mount plan with `publish`, so it could not catch a shared input error. Version 3832 was wrong in all
those repositories: `updates_faf_files.csv` has two rows for fileId 18 / 3832 (a broken
`projectiles_3832.nx2`, not a zip, and the real `projectiles.3832.nx2`), the tie picked the broken one
and 3832 shipped without projectiles. Fixed (highest row id wins; a mounted part that is missing or
not a zip fails publish); 3832 republished and verified. Lesson: the legacy tables need integrity
checks, and `verify` needs an independent reference (`mount-check` covers the mount rule).

**Downloads** (Steam; GOG within a few hundred bytes):

| Case | Content | Manifest |
|---|---|---|
| Fresh 3830 | 478 MB | 0.9 MB |
| Fresh 3720 | 77 MB | |
| Fresh 3840 (whole exe chain, 193 hops; 10 s, 1.3 GB peak memory) | 483 MB | 1.0 MB |
| Update 3830 -> 3838 | 14.4 MB | 0.14 MB (delta) |
| Update 3838 -> 3840 | 0.01 MB | 0.01 MB (delta) |
| Update 3830 -> 3840 | 16.6 MB | |
| All 197 versions in sequence | 660 MB | |

Before manifest deltas, every update also fetched the whole manifest (3.6-4.0 MB of JSON, 10.6-10.8k
entries), which dominated small updates. Over HTTP on localhost: fresh 3830 in 6.2 s, update 3830 ->
3840 in 1.6 s. Client store: ~1.7 GB per version, 5.0 GB for the whole history; default limit 3 GB.

**Compliance gate** (budgets are placeholders until counsel sets them). Over all 197 versions:
overlay 6,285 recipes carry some retail bytes, only 2 >= 64 KB (max 120 KB, 2.4 MB in total). At a
64 KB overlay budget one recipe fails (`units/urb2303/urb2303_specteam.dds`, Steam only, 103 KB) and
Steam installs from 3759 on fail with "no usable recipe", the gate working as intended; at 128 KiB all
versions verify on both editions. Writing the gate found that loose-file extra sources (e.g.
`bin/MohoEngine.dll`) were missing from dictionaries, which had left 20 textures leaking 0.1-3.2 MB.

**Exe: anchors vs. chain.** One retail anchor per build put 388 anchors of 185-330 KB retail code
each into the repository (95 MB). Anchoring only the first build and chaining later builds by bsdiff
(0-5 KB each) brings the exe leak to 0.5 MB (2 anchors, 5 tiny chain patches) and the repository from
1,011 MB to 779 MB. Cost: a fresh install walks the chain (CPU and memory, see table).

**Signing.** Two-level Ed25519 (offline root delegates release keys; release key signs the index
with sequence and expiry). Nine attack scenarios rejected as intended (`out/signing_tests.txt`), now
part of the test suite.

**Still open.** Launching the game from a tree (generated init, non-part files such as
`init_faf.lua` and DLLs); exact patch literals instead of the window lower bound; HDiffPatch
comparison; reverse and skip manifest deltas; previous-version chains for overlay files; key
revocation and root rotation.

### 3.14 Channels and server-side clean-up (Nov 2026)

**Problem.** FAF has two kinds of releases. *Stable* releases from the fa repo are numbered versions
that must stay installable for replays. *fafdevelop* is a snapshot of the development state: each new
snapshot replaces the previous one. In the legacy system those files are overwritten in place. A
repository that only ever adds versions would fill with dead develop snapshots. A repository whose
versions change content would break everything that relies on immutability: content-addressed
caching, manifest deltas, the client's held manifests, and rollback protection.

**Decision: channels with immutable builds.** A repository has named channels (`stable`, `develop`,
...). Each channel has its own signed index and manifests. All channels share one blob store, so
content that develop and stable have in common is stored and downloaded once.

- A develop snapshot is a new **build** with its own increasing number (e.g. the CI build number).
  "Overriding" means publishing build n+1, never rewriting build n. The newest listed build is the
  channel's latest; a client that asks for no version gets it. A revert is published as a new build
  with the old content, so the sequence and build numbers only ever go up.
- **Retention** per channel: `publish --keep N` lists only the N newest builds in the channel's index.
  Stable keeps everything (the default). As a side effect, the last N develop builds stay installable,
  so recent develop replays become reproducible.
- **Channel-scoped keys.** `keys.json` says which channels each release key may sign. A CI key that may
  sign `develop` cannot sign `stable`, so a leaked CI key cannot touch the stable channel.
- **The client** keeps trust state, held manifests and trees per channel. The tree count limit
  applies per channel, so following develop does not push stable trees out of the cache. The store is
  shared, so switching between channels downloads only what differs.

**Decision: garbage collection on the server.** Publishing never deletes. Retention drops builds from
an index, and their blobs then become garbage. `gc` removes them:

- **Mark:** live objects are `keys.json`, every channel's `index.json`, every listed manifest with
  its packed and delta blobs, and every blob a recipe of a listed manifest references (entries and aux
  nodes). Blobs are shared, so the mark covers all channels at once.
- **Sweep with a grace period.** A client may have fetched an index just before a build was dropped.
  Also, `publish` uploads blobs before the index that references them. So an object is deleted only
  after it has been unreferenced for longer than a grace period (default 24 h). `gc` records when it
  first saw each object unreferenced (`gc-state.json` in the repository) and forgets objects that
  become referenced again.
- **Fail closed.** If any channel index or listed manifest is missing, unreadable or does not match its
  signed hash, `gc` deletes nothing: an incomplete mark would delete live blobs.
- **Dry run by default.** `--delete` applies the sweep. `--check` reports missing references and blobs
  whose size differs from what the manifest says, i.e. it checks that the repository is complete.
- **One writer.** Object storage has no locks, so `publish`, `push` and `gc` for a repository run as
  one serialised job.

Expected garbage (measured on the local repositories, section 3.13): stable produces almost none,
because one-run publishes are deterministic (0 unreferenced blobs in all six test repositories).
Stable needs `gc` only after a republish with other settings, an input fix, or an aborted push.
Develop produces garbage with every build that falls out of retention. The repository then holds
blobs for the retained builds, not for the whole history.

**Releases from the fa repo.** New releases have no legacy files or MD5 rows. `publish --release
<version>=<source>` takes a source tree instead: a directory, or better a zip of it
(`git archive --format=zip <tag>`). Each top-level folder that has a part in `updates_faf.csv` becomes
that part, as the deployment zips it, and `init_faf.lua` becomes the init file. From a zip, parts are
read in place from its central directory, like the legacy zips. That matters: unpacking about 6,000
files per version exhausted the test machine's inodes after 106 versions; a zip costs one file. A part whose folder the tree lacks is not supplied, so the previous one stays current. That
also matches the deployment: `modules` left the fa repo long ago, but every version up to 3840 still
mounts `modules.3677.nxt`. The first test run, which treated a release as a full snapshot, missed
exactly those 14 files.

**Published manifests never change.** A develop CI run publishes the retained window, so earlier builds
are patch bases for the new one. Without a guard, the oldest build of each window loses its
previous-build recipes and its manifest changes. Followers then lose their delta base and fetch the
full packed manifest (0.33 MB instead of a few KB). `publish` therefore keeps a channel's existing
manifests and writes only new ones; `--rewrite` replaces them deliberately (other settings, fixed
inputs).

**Test against the fa repo** (`scripts/fa-repo-test.sh`, local clone at Dec 2020):

- *Stable from git tags 3715..3719.* Manifests are byte-identical to those published from the shipped
  legacy files. Every version installs and verifies against the legacy files (not the git trees) on
  Steam and GOG. So the shipped parts are exactly the deployment of the tag, for these versions.
- *All tags* (185 of the 197 shipped versions have a numeric tag; tags fetched Nov 2026). 107 versions
  equal their tag, apart from the `modules` part. The other 78 fail `verify` against the shipped
  files on both editions, for known reasons:
  - *Build stamping* (30 versions, among them every version from 3812 to 3840): the deployment writes
    `GameType` and the commit hash into `lua/version.lua`, switches off the debug flags in
    `lua/shared/components/DebugComponent.lua`, and generates the changelog data
    (`lua/ui/lobby/changelog*`).
  - *Early layout* (9 versions, 3608..3625): folders that were not yet shipped as these parts.
  - *Other content* (39): the `.nxt` era 3626..3676, whose shipped zips contain files the tag lacks
    (e.g. 270 textures and the keymap files at 3626) plus a 0-byte junk entry
    `factory-panel_brd_ul`, and lobby hotfixes; and a few tags that point at a different commit than
    the one deployed (3770, 3775: the tag has 11 Mercy effect files the shipped part lacks; 3805, 3811,
    3836).

  So the shipped files remain the source of truth for the history. A git importer reproduces new
  releases only if it applies the same build steps (version stamp, debug flags, generated changelog).
  The CronJob therefore takes the deployment's output as its input, and the git importer serves as a
  check whose expected differences are exactly those build steps.
- *Develop from `deploy/fafdevelop`* (every 5th of 27 commits after 3719 plus the tip, as builds
  20001..20006, keep 3, one CI round each: publish, push to a mirror, gc, follower update, verify).
  The mirror stays at 95 MB (about 3,860 blobs) once retention starts. Each gc deletes the 1.6 MB
  that only the dropped build used. Every follower update is a manifest delta and downloads under
  0.01 MB of content. After all rounds, stable 3719 still installs from scratch from the mirror and
  verifies.

**Where the publisher runs: a Kubernetes CronJob on the FAF server** (decided Nov 2026), not CI. The
job has everything mounted locally: the featured-mod files the existing deployment writes, the version
table (database), the retail installs of every edition, and the repository. This shapes the next step:

- *Input.* Production keeps the existing deployment: it writes the `.nx2` parts and
  `updates_faf_files` rows, and the job turns new rows into repository versions (the legacy importer,
  reading the database instead of the CSV export and checking the MD5 of each new row). The git-tree
  importer remains as an independent check, and as the path if the `.nx2` deployment is retired.
- *Incremental update mode.* Each run publishes only the versions the source has and the channel does
  not, against the newest published version as the base. Earlier contents come from the local files
  and earlier manifests from the local repository, so there is no "republish the full list or window"
  any more. Jobs are made only for new contents. The exe patches from the base build, and the aux nodes
  are taken from the base's manifest (no new retail anchor).
- *Fast no-op.* The job runs every few minutes and must exit in seconds when nothing changed: highest
  row id for stable, a content fingerprint of the current files for develop.
- *fafdevelop.* Its files are overwritten in place. When they differ from the head build, the job
  publishes the next build number, applies retention and runs gc. Develop builds also patch against
  the stable base, since both are local.
- *Single writer.* `concurrencyPolicy: Forbid` plus a lock file on the repository volume (for manual
  runs). If the repository directory is served directly (web server or CDN in front), `push` is not
  needed in production and gc runs on the directory.
- *State on volumes.* The gate's retail window index (2.2 GB, rebuilt on every run today) is kept on a
  persistent volume; retail does not change.
- *Keys.* Release keys as Kubernetes Secrets, one CronJob per channel with its own key; the root key
  stays offline.
- *Legal.* Retail installs on the FAF server are read, never served; this belongs in the same review
  as the leak budgets.

Still open independently of that: develop builds have no exe of their own yet (the fa repo does not
contain it); without `:<exe>` in `--release` the newest legacy exe applies. The develop test uses the
tree's `init_faf.lua`, because `init_fafdevelop.lua` is a developer-mode init.

## 4. Test field (Rust)

Goal: measure every assumption above with real data before building the product.
All original content stays local; nothing is uploaded.

Status (Nov 2026): phases 1-3 are done (results in 3.12), and a large part of phase 4 as the
prototype (3.13, 3.14); what remains of phase 4 is the game launch and the client decision.

### Inputs (on the test machine)

The concrete paths are in [`README.md`](README.md) ("Inputs") and [`CLAUDE.md`](CLAUDE.md).

- Steam and GOG installations: available. Retail CD + patch 3599 (+ language): not yet; everything is
  hash-based, so an edition is added by scanning it.
- All FAF released versions: the legacy files (2,303 files) with the version tables.
- Local clone of the fa repo: available.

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

- Overlay materialization (hardlinks: done), generated init file and mount test in the real game
  (not done).
- Load time loose files vs. uncompressed zip.
- Decide client integration (Java in the FAF client vs. Rust CLI).

### Suggested crates

- `zip` (central directory reading, raw entry access), `flate2`
- `zstd` (with `zstd-safe` for `refPrefix` / patch-from)
- `hdiffpatch` bindings or FFI, `qbsdiff` / `bsdiff`
- `sha2` and/or `blake3`
- `rayon` (parallel hashing / patch generation), `walkdir`, `serde` + `serde_json`
- `clap` for the CLI

---

## Appendix A. Existing solutions (survey)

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
