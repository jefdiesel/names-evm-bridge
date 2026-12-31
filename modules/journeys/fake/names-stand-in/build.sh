#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Builds the stand-in wallet module's .lgx (Nix build host): build.sh <out dir>. TEST ONLY.
set -euo pipefail
OUT=$(mkdir -p "$1" && cd "$1" && pwd); HERE=$(cd "$(dirname "$0")" && pwd)
SCR=$(mktemp -d "${TMPDIR:-/tmp}/names-stand-in.XXXXXX"); trap 'rm -rf "${SCR:?}"' EXIT
cp -R "$HERE/." "$SCR/m"; cd "$SCR/m"
if [ ! -f rust-lib/Cargo.lock ]; then echo "rust-lib/Cargo.lock is missing"; exit 1; fi
nix build .#lgx-portable -o "$SCR/result"; cp -fL "$SCR"/result/*.lgx "$OUT/"; ls "$OUT"
