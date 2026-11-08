#!/usr/bin/env bash
# Releases built from the fa repo instead of the legacy files, in one repository with two channels:
#
# 1. stable: tags (default 3715..3719) exported with `git archive`, published with --release. Their
#    manifests are compared with the same versions published from the legacy files, and every version
#    is installed and verified against the legacy files (independent of the git trees) on both editions.
# 2. develop: snapshots of a branch (default every 5th commit of deploy/fafdevelop after 3719, plus its
#    tip) as builds 20001, 20002, ... Each round is one CI run: publish the retained window (--keep),
#    push to a mirror, gc the mirror and the publisher copy, update a follower client and verify it.
#    Grace 0 stands for "the grace period has passed" between rounds.
#
#   scripts/fa-repo-test.sh
#   FA=../fa TAGS=3718,3719 KEEP=2 scripts/fa-repo-test.sh
#
# The default tags equal what was shipped. Other ranges report known differences (DESIGN-NEXT.md 3.14):
# the deployment stamps lua/version.lua, switches off DebugComponent's debug flags and generates the
# changelog (all versions from 3812 on), early versions used another layout, and some tags point at a
# different commit than the one deployed.
#
# Reads the fa repo only through `git archive` (no checkout, no fetch). Each version is exported as one
# zip (not unpacked: thousands of files per version exhaust inodes quickly). Output in $OUT (default
# work/fa-test); the zips are kept in $OUT/trees between runs.
set -euo pipefail
cd "$(dirname "$0")/.."
FA=${FA:-../fa}
OUT=${OUT:-work/fa-test}
TAGS=${TAGS:-3715,3716,3717,3718,3719}
DEV_BRANCH=${DEV_BRANCH:-origin/deploy/fafdevelop}
DEV_FROM=${DEV_FROM:-refs/tags/3719}
DEV_EVERY=${DEV_EVERY:-5}
KEEP=${KEEP:-3}
MAX_LEAK=${MAX_LEAK:-131072}
STEAM=${STEAM:-"$HOME/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance"}
GOG=${GOG:-"$HOME/faf/faf-gog"}
BIN=target/release/faf-deltaforge
# reproducible: never pick up the config file of the user running the script
export FAF_DELTAFORGE_CONFIG=/dev/null

cargo build --release --quiet
rm -rf "$OUT/repo" "$OUT/repo-legacy" "$OUT/mirror" "$OUT/work-"*
mkdir -p "$OUT/trees" "$OUT/keys"
[ -f "$OUT/keys/root.key" ] || $BIN keygen --out "$OUT/keys/root" >/dev/null
[ -f "$OUT/keys/release.key" ] || $BIN keygen --out "$OUT/keys/release" >/dev/null
[ -f "$OUT/keys/ci.key" ] || $BIN keygen --out "$OUT/keys/ci" >/dev/null
for r in repo repo-legacy; do
  $BIN delegate --root-key "$OUT/keys/root.key" --out "$OUT/$r/keys.json" \
    --release-pub "$OUT/keys/release.pub" --release-pub "$OUT/keys/ci.pub=develop" >/dev/null
done
export_tree() { # <ref> <zip>
  [ -f "$2" ] && return
  local out; out=$(realpath -m "$2")
  git -C "$FA" archive --format=zip -o "$out.tmp" "$1"
  mv "$out.tmp" "$out"
}
gate=(--max-leak "$MAX_LEAK" --leak-report "$OUT/leak_gate.csv")
fail=0

echo "== stable: tags $TAGS from $FA"
rel=()
for t in ${TAGS//,/ }; do
  export_tree "refs/tags/$t" "$OUT/trees/$t.zip"
  rel+=(--release "$t=$OUT/trees/$t.zip")
done
$BIN publish --repo "$OUT/repo" --sign-key "$OUT/keys/release.key" "${gate[@]}" "${rel[@]}" | tail -1
$BIN publish --repo "$OUT/repo-legacy" --versions "$TAGS" --sign-key "$OUT/keys/release.key" "${gate[@]}" | tail -1
for t in ${TAGS//,/ }; do
  if cmp -s "$OUT/repo/channels/stable/manifests/$t.json" "$OUT/repo-legacy/channels/stable/manifests/$t.json"; then
    echo "manifest $t: identical to the one from the legacy files"
  else
    echo "manifest $t: DIFFERS from the one from the legacy files"; fail=1
  fi
done
for ed in steam gog; do
  root=$STEAM; [ $ed = gog ] && root=$GOG
  for t in ${TAGS//,/ }; do
    $BIN install --repo "$OUT/repo" --pubkey "$OUT/keys/root.pub" --retail "$root" --work "$OUT/work-$ed" --version "$t" 2>/dev/null | sed 's/; tree .*//'
    # reference from the legacy files, not from the git trees
    $BIN verify --retail "$root" --work "$OUT/work-$ed" --version "$t" | grep -q " 0 wrong/missing, 0 extra" || { echo "VERIFY FAILED $ed $t"; fail=1; }
  done
done

echo "== develop: every ${DEV_EVERY}th commit of $DEV_BRANCH after $DEV_FROM, keep $KEEP"
commits=$(git -C "$FA" rev-list --reverse "$DEV_FROM..$DEV_BRANCH" | awk "NR%$DEV_EVERY==0")
commits="$commits $(git -C "$FA" rev-parse "$DEV_BRANCH")"
build=20000
window=()
for c in $commits; do
  build=$((build + 1))
  export_tree "$c" "$OUT/trees/dev-$build.zip"
  window+=("$build=$OUT/trees/dev-$build.zip")
  [ ${#window[@]} -gt "$KEEP" ] && window=("${window[@]:1}")
  args=(); for w in "${window[@]}"; do args+=(--release "$w"); done
  echo "-- build $build = ${c:0:10} (window ${window[*]%%=*})"
  $BIN publish --repo "$OUT/repo" --channel develop --keep "$KEEP" --sign-key "$OUT/keys/ci.key" --index-valid-days 7 "${gate[@]}" "${args[@]}" | grep -E "^retention|^kept|^repository"
  $BIN push --from "$OUT/repo" --to "$OUT/mirror" | tail -1
  $BIN gc --repo "$OUT/mirror" --delete --grace-hours 0 | tail -1
  $BIN gc --repo "$OUT/repo" --delete --grace-hours 0 >/dev/null
  $BIN install --repo "$OUT/mirror" --pubkey "$OUT/keys/root.pub" --retail "$STEAM" --work "$OUT/work-follower" --channel develop 2>/dev/null | sed 's/; tree .*//'
  $BIN verify --retail "$STEAM" --work "$OUT/work-follower" --channel develop --version "$build" --release "$build=$OUT/trees/dev-$build.zip" | grep -q " 0 wrong/missing, 0 extra" || { echo "VERIFY FAILED develop $build"; fail=1; }
  echo "   mirror: $(du -sm "$OUT/mirror" | cut -f1) MB, $(find "$OUT/mirror/blobs" -type f | wc -l) blobs"
done

echo "== after all rounds"
$BIN gc --repo "$OUT/mirror" --check | tail -1 || fail=1
last=${TAGS##*,}
$BIN install --repo "$OUT/mirror" --pubkey "$OUT/keys/root.pub" --retail "$GOG" --work "$OUT/work-stable-fresh" --version "$last" 2>/dev/null | sed 's/; tree .*//'
$BIN verify --retail "$GOG" --work "$OUT/work-stable-fresh" --version "$last" | grep -q " 0 wrong/missing, 0 extra" || { echo "VERIFY FAILED stable $last after develop gc"; fail=1; }
[ $fail = 0 ] && echo "fa-repo-test: all checks passed" || { echo "fa-repo-test: FAILED"; exit 1; }
