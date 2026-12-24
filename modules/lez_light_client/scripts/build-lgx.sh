#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Builds the lez_light_client module lgx with its build identity, the same way as
# modules/build-lgx.sh does for lez_bridge: the short git commit and the UTC date go into
# rust-lib/build-id.txt (config().build; without it a module build is named v<version>, as the
# catalog's release build is). Nix builds a
# git checkout from its tracked files only, and build-id.txt is not tracked, so the module
# folder is copied to a scratch directory (no .git) and built there. Build host only (Nix).
#
#   modules/lez_light_client/scripts/build-lgx.sh <out dir>
set -euo pipefail
OUT=${1:?give an output directory}
HERE=$(cd "$(dirname "$0")/.." && pwd)
commit=$(git -C "$HERE" rev-parse --short=7 HEAD)
[ -n "$(git -C "$HERE" status --porcelain -- .)" ] && commit="$commit-dirty"
built=$(date -u +%Y-%m-%dT%H:%MZ)
mkdir -p "$OUT"; OUT=$(cd "$OUT" && pwd)
SCR=$(mktemp -d "${TMPDIR:-/tmp}/lez-lc-build.XXXXXX")
trap 'rm -rf "${SCR:?}"' EXIT
rsync -a --exclude target --exclude 'result*' --exclude generated --exclude logos-rust-sdk-src "$HERE/" "$SCR/lez_light_client/"
printf 'commit=%s\nbuilt=%s\n' "$commit" "$built" > "$SCR/lez_light_client/rust-lib/build-id.txt"
echo "lez_light_client build id: commit $commit, built $built"
(cd "$SCR/lez_light_client" && nix build .#lgx -o "$SCR/result")
cp -L "$SCR"/result/*.lgx "$OUT/"
shasum -a 256 "$OUT"/*.lgx
