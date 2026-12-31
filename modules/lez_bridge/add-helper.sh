#!/bin/bash
# add-helper.sh <lez_bridge.lgx> <release-prover folder> <out.lgx>: the same package with the proof helper inside, at
# release-prover/ beside the plugin, where the module looks. Needs `lgx` (set LGX). Basecamp refuses to start a module
# whose folder differs from its package, so the helper can't be dropped in after installing. Unsigned: sign the result.
set -euo pipefail
LGX=${LGX:-lgx}; in=$(realpath "$1"); helper=$(realpath "$2"); out=$3; V=darwin-arm64 # the proof needs an Apple chip
[ -x "$helper/release-prover.sh" ] || { echo "no executable release-prover.sh in $helper" >&2; exit 1; }
t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
"$LGX" extract "$in" --variant $V --output "$t" >/dev/null
main=$(find "$t" -name lez_bridge_plugin.dylib); [ -n "$main" ] || { echo "no $V plugin in $in" >&2; exit 1; }
d=$(dirname "$main"); rm -rf "$d/release-prover" "$d/assets"; mkdir "$d/release-prover"; cp -p "$helper"/* "$d/release-prover/"
cp "$in" "$out"; chmod u+w "$out"
"$LGX" add "$out" --variant $V --files "$d" --main lez_bridge_plugin.dylib --yes >/dev/null
"$LGX" verify "$out"
