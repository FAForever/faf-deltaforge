# deltaforge-nx

Measurement test field (Rust) for the next-generation FAF patching system, successor of
BiReUS (`~/faf/BiReUS`, Python) and of the never-released Java **Deltaforge**
(https://github.com/Brutus5000/deltaforge, public, last commit Aug 2020; its README/`PatchTaskV1`
are worth a look). **Read `DESIGN-NEXT.md` first**: design, hard requirements, test plan.

Hard rule: never distribute copyrighted original game content; derived files only as patches
against content the client already has. Original content stays local; nothing gets uploaded.

## Inputs (all local)
- Steam retail: `~/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance`
- GOG retail: `~/faf/faf-gog`
- Retail CD + patch 3599: **skipped for now** (add later, everything is hash-based)
- FAF legacy files: `~/faf/legacy-featured-mod-files/updates_faf_files` (2303 files, 49 GB:
  ~1350 .nx2, ~500 .nxt, 215 ForgedAlliance*.exe, init_faf*.lua, dlls)
- Version mapping: `data/updates_faf.csv` (logical files: `?,id,filename,path`, 18 rows; path is
  `bin` or `gamedata`) and `data/updates_faf_files.csv` (`row,fileId,version,name,md5,obsolete`,
  2252 rows, versions 1..3840). Newer than the Feb 2021 DB dump in `~/faf/faf-db-dump/dump.sql`
  (1452 rows); schema in `~/faf/db/migrations/V107__baseline_schema.sql`. MD5s allow verifying
  the files on disk. Two rows can share (fileId, version): fileId 18 / 3832 has a broken
  `projectiles_3832.nx2` (row 2657, not a zip) and the real `projectiles.3832.nx2` (row 2658);
  `faf::read_rows` keeps the highest row id.
- fa repo clone: `~/faf/fa` (6082 commits). The `shipped` files are the source of truth, not git.
- Machine: 16 cores, 31 GB RAM, 512 GB free.

## Facts established
- **Version resolution:** FAF version N = for each logical file (fileId), the row with the highest
  `version` <= N. A version lacking a row for a file means "use the previous version's file".
  Confirmed by the user. The FAF client has no mapping; it just mounts the zips into the SupCom VFS.
- `.nxt` / `.nx2` are plain zips, each a **full snapshot** of one mod part (not a delta); e.g.
  lua.3677.nxt has 317 entries, lua.3705.nx2 has 366. Manifests can be built from zip central
  directories (CRC32 + size) without extracting.
- **Steam vs GOG** (`out/*.jsonl`, 24.7k / 25.0k entries): 24,573 identical; only 7 differ:
  `bin/SupremeCommander.exe` (Steam 13.2 MB / GOG 12.4 MB) and 6 `lua.scd` UI files
  (`lua/ui/lobby/{gamecreate,gameselect,lobby,lobbycomm,restrictedunitsdata}.lua`,
  `lua/ui/menus/main.lua`). Other differences are only DirectX redists in different folders
  and `steam_api.dll`/`steam_appid.txt`. So one baseline + a few per-edition variants; the exe
  is the real edition-specific problem (215 FAF exe builds patch from it).
- Old Deltaforge learnings: it patched tag-to-tag (version chains) and recursively through
  archives (the IO amplification we want to avoid); its `ADD` action copied a target file that
  equals the baseline into the patch, which would leak original content (our compliance check
  in 4.7 must prevent this). Useful ideas kept: JGraphT-style shortest path over recipes,
  CRC32 pre-filter. Branch `feature/zip-merger` (2019) unread.

## Toolchain notes
- cargo 1.99 (updated by the user; the old 1.73 could not build current crates).
- Crates: clap, zip 9 (`name()` returns Result; use `name_raw()`), sha2 0.11, rayon, walkdir,
  serde/serde_json, anyhow. Planned for Phase 3: zstd (zstd-safe, patch-from), bsdiff/qbsdiff,
  HDiffPatch bindings, blake3. `bsdiff` CLI is not installed; `zstd` CLI is.

## Status / commands
Done (Phase 1): `deltaforge-nx scan-retail <root> -o out/x.jsonl` (loose files + every
zip/scd entry, sha256 of uncompressed content, ~2 s per install) and
`deltaforge-nx diff-retail a.jsonl b.jsonl`. `out/` holds steam.jsonl and gog.jsonl.

Next (Phase 2, `scan-faf`): parse the CSVs, resolve manifests for every version 1..3840 with the
rule above, hash entries of all legacy zips (verify MD5s), classify each entry vs the retail
baseline (identical / derived / FAF-authored), report overlay size per version, change
frequency per file and "retroactive copies" (originals appearing in later versions); also check
whether any FAF version needs to hide a retail file (design item 4.11-2). Then Phase 3
(`simulate`: zstd / bsdiff / HDiffPatch, keyframe thresholds, compliance check, download-size
scenarios per edition).

Naming: project and crate are called `deltaforge-nx`. Nothing is committed yet (git repo exists
via cargo init, user decides when to commit).
