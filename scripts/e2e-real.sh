#!/usr/bin/env bash
# End to end on the REAL inputs (retail installs + legacy FAF files, see CLAUDE.md): signed publish,
# then install + verify of every version, in ascending order, on every edition.
#
#   scripts/e2e-real.sh                      # versions 3830,3832,3840
#   VERSIONS=3608,3700,3840 scripts/e2e-real.sh
#   FRESH=1 scripts/e2e-real.sh              # also a fresh install of the last version (long chains)
#
# Paths: FAF_DELTAFORGE_LEGACY_DIR, FAF_DELTAFORGE_BASELINES, FAF_DELTAFORGE_ROOTS (comma separated) override the CLI defaults;
# MAX_LEAK: overlay leak budget (default 128 KiB, as in the full-history runs; 64 KiB fails one Steam
# texture, see DESIGN-NEXT.md). STEAM / GOG name the retail roots to install against. Output goes to $OUT (default work/e2e-real).
set -euo pipefail
cd "$(dirname "$0")/.."
VERSIONS=${VERSIONS:-3830,3832,3840}
OUT=${OUT:-work/e2e-real}
STEAM=${STEAM:-"$HOME/.local/share/Steam/steamapps/common/Supreme Commander Forged Alliance"}
GOG=${GOG:-"$HOME/faf/faf-gog"}
BIN=target/release/faf-deltaforge
# reproducible: never pick up the config file of the user running the script
export FAF_DELTAFORGE_CONFIG=/dev/null

cargo build --release --quiet
rm -rf "$OUT/repo" "$OUT/work-"*
mkdir -p "$OUT/keys"
[ -f "$OUT/keys/root.key" ] || $BIN keygen --out "$OUT/keys/root"
[ -f "$OUT/keys/release.key" ] || $BIN keygen --out "$OUT/keys/release"
$BIN delegate --root-key "$OUT/keys/root.key" --release-pub "$OUT/keys/release.pub" --out "$OUT/repo/keys.json"
$BIN publish --repo "$OUT/repo" --versions "$VERSIONS" --sign-key "$OUT/keys/release.key" --leak-report "$OUT/leak_gate.csv" --max-leak "${MAX_LEAK:-131072}"

fail=0
for ed in steam gog; do
  root=$STEAM; [ $ed = gog ] && root=$GOG
  for v in ${VERSIONS//,/ }; do
    $BIN install --repo "$OUT/repo" --pubkey "$OUT/keys/root.pub" --retail "$root" --work "$OUT/work-$ed" --version "$v"
    $BIN verify --retail "$root" --work "$OUT/work-$ed" --version "$v" || fail=1
  done
done
if [ "${FRESH:-0}" = 1 ]; then
  last=${VERSIONS##*,}
  $BIN install --repo "$OUT/repo" --pubkey "$OUT/keys/root.pub" --retail "$STEAM" --work "$OUT/work-fresh" --version "$last"
  $BIN verify --retail "$STEAM" --work "$OUT/work-fresh" --version "$last" || fail=1
fi
[ $fail = 0 ] && echo "e2e-real: all versions verified on both editions" || { echo "e2e-real: VERIFY FAILED"; exit 1; }
