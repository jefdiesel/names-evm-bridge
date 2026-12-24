#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Reproducible guest builds on a Colab runtime (or any Linux root shell where containers cannot run):
# scripts/repro-build.sh unchanged, with the chroot `docker` stand-in (scripts/repro-chroot/docker) on PATH.
# Run it from a copy of the repository (at least lez-bridge/, scripts/, networks/, VERSIONS.toml: make one
# with `git archive <commit> lez-bridge scripts networks VERSIONS.toml | gzip > src.tgz`).
#
#   scripts/repro-chroot/colab.sh setup                      apt (skopeo, umoci, clang), rustup, rzup rust 1.97.0
#   scripts/repro-chroot/colab.sh run [repro-build.sh options]   ids, ELFs and recorded exports under OUT
#
# OUT (default <copy>/../repro-out): steps.log, repro.err, ids.txt, elf/ (+ SHA256SUMS); the recorded exports
# are in $DSHIM_HOME/exports (default /content/dshim), for DSHIM_REPLAY on a host with no Docker
# (docs/REPRODUCIBLE-BUILDS.md, "Without Docker"). `run` takes an hour or more: detach it
# (nohup setsid scripts/repro-chroot/colab.sh run ... &) and watch steps.log for REPRO-EXIT.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); SRC=$(cd "$HERE/../.." && pwd)
OUT=${OUT:-$SRC/../repro-out}; mkdir -p "$OUT"; OUT=$(cd "$OUT" && pwd)
log() { echo "[$(date -u +%H:%M:%S)] $*" | tee -a "$OUT/steps.log"; }
[ "$(uname -s)" = Linux ] && [ "$(id -u)" = 0 ] || { echo "colab.sh: Linux and root only (a Colab runtime)" >&2; exit 2; }
case ${1:-} in
setup)
  export PATH=$HOME/.cargo/bin:$HOME/.risc0/bin:$PATH
  apt-get -qq update > /dev/null
  apt-get -qq install -y skopeo umoci clang pkg-config libssl-dev > "$OUT/apt.log" 2>&1 || { tail -5 "$OUT/apt.log"; exit 1; }
  tc=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$SRC/lez-bridge/rust-toolchain.toml")
  [ -x "$HOME/.cargo/bin/rustup" ] || curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "$tc" > /dev/null
  [ -x "$HOME/.risc0/bin/rzup" ] || curl -sSL https://risczero.com/install | bash > /dev/null
  rr=$(python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb"))["toolchain"]["risc0_rust"]["v"])' "$SRC/VERSIONS.toml")
  "$HOME/.risc0/bin/rzup" install rust "$rr" 2>&1 | tail -2
  install -m 755 "$HERE/docker" /usr/local/bin/docker
  log "setup done: $(skopeo --version); $(umoci --version); host rust $tc; risc0 rust $rr"
  ;;
run)
  shift
  export PATH=$HOME/.cargo/bin:$HOME/.risc0/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
  [ "$(command -v docker)" = /usr/local/bin/docker ] && cmp -s /usr/local/bin/docker "$HERE/docker" \
    || { echo "colab.sh: /usr/local/bin/docker is not this copy's stand-in: run setup" >&2; exit 1; }
  cd "$SRC"
  log "repro-build $*"
  set +e
  scripts/repro-build.sh "$@" --elf-dir "$OUT/elf" --out "$OUT/ids.txt" 2> "$OUT/repro.err" | tee -a "$OUT/steps.log"
  rc=${PIPESTATUS[0]}
  log "REPRO-EXIT $rc"
  exit "$rc"
  ;;
*) sed -n '4,15p' "$0"; exit 2 ;;
esac
