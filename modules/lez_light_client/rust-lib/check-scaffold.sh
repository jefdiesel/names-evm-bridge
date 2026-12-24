#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# The scaffold copy the unit tests compile against (testdata/scaffold/provider_gen-lez_light_client.rs.txt)
# is what the module build generates: logos-lidl-gen of the builder pin (c1572d8, logos-rust-sdk
# r48pf9…-source) on lez_light_client.lidl, with beacon_api_module's contract (the 5914fdbb module's
# derived .lidl) and lez_core.lidl (lez_core's contract, through dependency_overrides) as dependencies,
# protocol 0.9.0 (the builder's
# logos-protocol). `check` regenerates it and compares; `refresh` rewrites the copy.
#   LIDL_GEN=/nix/store/yg917myh4f3kpg8nncjyj78qm7164q9x-logos-lidl-gen-0.1.0/bin/logos-lidl-gen
#   BEACON_LIDL=/nix/store/3m73a5mnqw319vaamiqfz0lh41gxjv3g-logos-beacon_api_module-derived-lidl/beacon_api_module.lidl
# Then `cargo check --lib` with generated/provider_gen.rs in place compiles the module build's
# cfg(not(test)) side (run it through the build host's cargo wrapper).
set -euo pipefail
cd "$(dirname "$0")"
: "${LIDL_GEN:?the logos-lidl-gen of the builder pin}" "${BEACON_LIDL:?beacon_api_module.lidl}"
out=$(mktemp)
trap 'rm -f "$out"' EXIT
"$LIDL_GEN" lez_light_client.lidl --provider --dep "beacon_api_module=$BEACON_LIDL" --dep lez_core=lez_core.lidl --protocol-version 0.9.0 -o "$out" >/dev/null
copy=testdata/scaffold/provider_gen-lez_light_client.rs.txt
case "${1:-check}" in
  refresh) cp "$out" "$copy"; echo "check-scaffold: refreshed $copy" ;;
  check) cmp -s "$out" "$copy" && echo "check-scaffold: $copy is the generator's output" || { echo "check-scaffold: $copy differs from the generator's output (run refresh)" >&2; exit 1; } ;;
  *) echo "usage: check-scaffold.sh [check|refresh]" >&2; exit 2 ;;
esac
