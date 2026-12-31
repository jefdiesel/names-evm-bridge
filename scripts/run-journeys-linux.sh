#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# run-journeys-linux.sh: run the LEZ Bridge Basecamp journeys on Linux x86_64 (RFP-022 Sup2: "the modules work on
# both Linux and MacOS"). The Linux twin of the Mac job's lgx, setup and journeys steps:
#   lgx       build the lez_bridge and lez_bridge_ui .lgx for linux-amd64 (`nix build .#lgx-portable`, the same
#             flake outputs and build id as modules/build-lgx.sh)
#   tools     get Basecamp 0.4.2 (inspector build), its inspector test framework, sway, and eth_rpc_module 0.2.1
#   setup     start a fresh, isolated Basecamp, install eth_rpc_module, lez_bridge and lez_bridge_ui through its
#             Package Manager, and save that as the test profile
#   journeys  run every <modules dir>/journeys/*.journey on its own copy of the profile, one at a time, on a headless
#             sway, then print the table and the result line:  JOURNEYS-DONE ok|FAIL pass=N fail=M
#             (only the step's run time, and under docker the container's removal, are logged after it)
#   all       lgx, tools, setup, journeys (the default)
#   standin   build the stand-in wallet (journeys/fake/names-stand-in; TEST ONLY) and save the test profile with it
#   fake      run journeys/fake/*.journey on played chains and wallet (fake/backend.mjs, loopback only), each with a
#             fresh backend and profile; JOURNEYS="66-… live/41-v9" picks some. Skipped: `# helper: beside|real`, whose
#             proof helper is a Mac program. Prints FAKE-DONE ok|FAIL pass=N fail=M. Uses journeys/kit/journey.mjs, the
#             kit's journey player with this app's additions.
# Journeys only read, plan and check. Nothing here signs, sends, or holds a key, wallet or password.
#
# Usage:  run-journeys-linux.sh <modules dir> [all|lgx|tools|setup|journeys|standin|fake]
#   <modules dir>  holds lez_bridge/, lez_bridge_ui/ and journeys/ (a checkout's modules/, or an archive of it)
#
# Needs: Linux x86_64, nix (flakes on; the Logos cache https://cache.nix.logos.co/public as a substituter helps a lot),
# rsync, curl, tar, node >= 20, and docker when the host glibc is older than 2.38 (see RUNTIME). With RUNTIME=host the
# host also needs what the docker image brings: perl, ss (iproute2), ps/pgrep (procps), setsid, and Qt's runtime
# libraries (OpenGL/EGL, fontconfig, freetype, xkbcommon) plus a font.
#
# Inputs, from the environment [default]:
#   KIT             REQUIRED. The headless kit's scripts folder (Alisher's basecamp-headless-kit, scripts/): bc-run.sh,
#                   sway-up.sh, resize.sh, ui.mjs, journey.mjs, _env.sh, _env.mjs. Its journey.mjs must have the
#                   showtext, fittext and dump commands these journeys use (the copy the Mac job runs has them;
#                   upstream 63fdb51 does not yet). Only read.
#   WORK            work folder; everything this script makes goes here [${TMPDIR:-/tmp}/lez-bridge-journeys-linux]
#   BUILD_COMMIT    commit for the module's build id [the checkout's, else unknown]
#   BUILD_DATE      build time for the build id [now, UTC, like 2026-12-24T10:00Z]
#   LGX_DIR         take the two .lgx from this folder instead of building them
#   BASECAMP_FLAKE  [github:logos-co/logos-basecamp/0.4.2]; its #bin-bundle-dir-inspector and #logos-qt-mcp are used
#   BASECAMP_BUNDLE an inspector bundle already built (folder with bin/LogosBasecamp) [nix build of BASECAMP_FLAKE]
#   QT_MCP          logos-qt-mcp already built (has test-framework/framework.mjs) [nix build of BASECAMP_FLAKE]
#   SWAY_BIN        sway binary [nix build of SWAY_FLAKE]
#   SWAY_FLAKE      [nixpkgs#sway-unwrapped]
#   WTYPE           wtype binary [nix build of WTYPE_FLAKE, nixpkgs#wtype]
#   ETH_RPC_LGX     eth_rpc_module package file [downloaded from ETH_RPC_URL and checked against ETH_RPC_SHA256]
#   ETH_RPC_URL     [https://github.com/logos-co/logos-modules-release/releases/download/eth_rpc_module-v0.2.1/eth_rpc_module-0.2.1.lgx]
#   ETH_RPC_SHA256  [727b9b8b319742e69d2d8ba3acc688d00f31cf37e9fdcb7114a2dbb553184f8b] (the Logos catalog's index.json)
#   PORT            inspector port [3940]
#   START_TIMEOUT   seconds to wait for Basecamp's inspector at each start [240]
#   RUNTIME         host | docker | auto [auto: docker when the host glibc is older than 2.38, which the portable
#                   Basecamp bundle needs; Ubuntu 22.04 has 2.35]. Docker runs Ubuntu 24.04 with /nix read-only, the
#                   work folder at /work, the modules at /src and the kit at /kit, on Docker's default network (the
#                   inspector port stays inside the container).
#   DOCKER_IMAGE    [lez-bridge-journeys-rt:24.04-u<uid>], built from the Dockerfile below when missing
#   CONTAINER       [lez-bridge-journeys-<uid>]; made for the run and removed after it (KEEP_CONTAINER=1 keeps it)
#   NODE            node binary [the one on PATH; for docker it must be in /nix/store, else nixpkgs#nodejs_22 is built]
#
# Each journey runs as RUN=brj-<journey> with a fresh copy of the saved profile's user dir and its own HOME (a copy of
# the setup run's HOME; XDG_DATA_HOME lives inside it). Header comments a journey may carry:
#   # size: <W> <H>                                    window size before the first step [1280 800]
#   # seed-positions: seeds/<file>.json                -> $HOME/.config/logos-lez-bridge/positions.json (no secret)
#   # seed-lez-blocks: seeds/<file>.json <cache name>  -> $HOME/.config/logos-lez-bridge/lez-blocks/<cache name>
# A journey passes when journey.mjs exits 0 and Basecamp's run.log has no QML error line. A journey that cannot
# start, or whose seed is refused, counts as failed.
# Results: $WORK/results/<stamp>/ (<journey>.log, .start.log, .qml-log.txt, .result.json, *.png, SUMMARY.txt);
# $WORK/results/latest points at the newest. Step logs: $WORK/logs/<step>.log.
set -u

die() { echo "run-journeys-linux.sh: $*" >&2; exit 2; }
log() { echo "$(date -u +%H:%M:%S) $*"; }

SRC_IN=${1:-}; STEP=${2:-all}
[ -n "$SRC_IN" ] || die "usage: run-journeys-linux.sh <modules dir> [all|lgx|tools|setup|journeys]"
[ -d "$SRC_IN" ] || die "no folder $SRC_IN"
SRC=$(cd "$SRC_IN" && pwd)
case "$STEP" in all|lgx|tools|setup|journeys|standin|save-names|fake) ;; *) die "unknown step $STEP (all|lgx|tools|setup|journeys)" ;; esac
SELF=$(readlink -f "$0")
INNER=${LBJ_INNER:-0}           # 1 = already inside the runtime (the container, or the host for RUNTIME=host)
WORK=${WORK:-${TMPDIR:-/tmp}/lez-bridge-journeys-linux}
mkdir -p "$WORK" || die "cannot make $WORK"; WORK=$(cd "$WORK" && pwd)
: "${KIT:?set KIT to the headless kit scripts folder (see the header)}"
[ -d "$KIT" ] || die "KIT $KIT is not a folder"; KIT=$(cd "$KIT" && pwd)
case "$WORK$SRC$KIT" in *[[:space:]]*) die "WORK, the modules folder and KIT must have no spaces in their paths" ;; esac
PORT=${PORT:-3940}; START_TIMEOUT=${START_TIMEOUT:-240}
UID_=$(id -u); GID_=$(id -g)
DOCKER_IMAGE=${DOCKER_IMAGE:-lez-bridge-journeys-rt:24.04-u$UID_}
CONTAINER=${CONTAINER:-lez-bridge-journeys-$UID_}
BASECAMP_FLAKE=${BASECAMP_FLAKE:-github:logos-co/logos-basecamp/0.4.2}
SWAY_FLAKE=${SWAY_FLAKE:-nixpkgs#sway-unwrapped}; WTYPE_FLAKE=${WTYPE_FLAKE:-nixpkgs#wtype}
ETH_RPC_URL=${ETH_RPC_URL:-https://github.com/logos-co/logos-modules-release/releases/download/eth_rpc_module-v0.2.1/eth_rpc_module-0.2.1.lgx}
ETH_RPC_SHA256=${ETH_RPC_SHA256:-727b9b8b319742e69d2d8ba3acc688d00f31cf37e9fdcb7114a2dbb553184f8b}
mkdir -p "$WORK/logs" "$WORK/tools"

for f in bc-run.sh sway-up.sh resize.sh ui.mjs journey.mjs _env.sh _env.mjs; do
  [ -f "$KIT/$f" ] || die "KIT has no $f"
done
for c in showtext fittext dump; do
  grep -q "^  $c:" "$KIT/journey.mjs" || die "KIT's journey.mjs has no '$c' command (the journeys use it)"
done
[ -d "$SRC/journeys" ] && [ -d "$SRC/lez_bridge" ] && [ -d "$SRC/lez_bridge_ui" ] || die "$SRC needs lez_bridge/, lez_bridge_ui/ and journeys/"

# A one-line KEY=VALUE store for tool paths, shared by the host and the container (all paths absolute, /nix/store or
# relative to WORK).
tools_get() { sed -n "s/^$1=//p" "$WORK/tools/env" 2>/dev/null | tail -1; }
tools_set() { touch "$WORK/tools/env"; grep -v "^$1=" "$WORK/tools/env" > "$WORK/tools/env.tmp"; echo "$1=$2" >> "$WORK/tools/env.tmp"; mv "$WORK/tools/env.tmp" "$WORK/tools/env"; }
lgx_field() {  # lgx_field <file.lgx> name|version|variants
  if [ "$2" = variants ]; then tar -tzf "$1" | sed -n 's|^variants/\([^/]*\)/$|\1|p' | sort | paste -sd, -; return; fi
  tar -xzOf "$1" manifest.json | "$NODE_HOST" -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>console.log(JSON.parse(s)[process.argv[1]]))' "$2"
}
NODE_HOST=${NODE:-$(command -v node || true)}

# ---------------------------------------------------------------------------------------------------------- lgx
step_lgx() {
  if [ -n "${LGX_DIR:-}" ] && [ "$(readlink -f "$LGX_DIR")" = "$WORK/out" ]; then
    echo "LGX-DONE FAIL LGX_DIR must not be $WORK/out"; return 1
  fi
  rm -rf "$WORK/out"; mkdir -p "$WORK/out"
  if [ -n "${LGX_DIR:-}" ]; then
    cp "$LGX_DIR"/*.lgx "$WORK/out/" || { echo "LGX-DONE FAIL no .lgx in $LGX_DIR"; return 1; }
  else
    command -v nix >/dev/null || { echo "LGX-DONE FAIL no nix"; return 1; }
    command -v rsync >/dev/null || { echo "LGX-DONE FAIL no rsync"; return 1; }
    local commit built scr
    if [ -n "${BUILD_COMMIT:-}" ]; then commit=$BUILD_COMMIT
    elif commit=$(git -C "$SRC" rev-parse --short=7 HEAD 2>/dev/null); then
      [ -n "$(git -C "$SRC" status --porcelain -- lez_bridge lez_bridge_ui 2>/dev/null)" ] && commit="$commit-dirty"
    else
      commit=${BUILD_COMMIT:-unknown}
    fi
    built=${BUILD_DATE:-$(date -u +%Y-%m-%dT%H:%MZ)}
    # Nix builds a git checkout from its tracked files only, so build from a copy outside any checkout.
    scr=$(mktemp -d "${TMPDIR:-/tmp}/lez-bridge-build.XXXXXX") || return 1
    rsync -a --exclude target --exclude 'result*' --exclude generated --exclude logos-rust-sdk-src \
      "$SRC/lez_bridge" "$SRC/lez_bridge_ui" "$scr/"
    printf 'commit=%s\nbuilt=%s\n' "$commit" "$built" > "$scr/lez_bridge/rust-lib/build-id.txt"
    log "lez_bridge build id: commit $commit, built $built"
    if ! (cd "$scr/lez_bridge" && nix build .#lgx-portable -o "$scr/result-module"); then
      rm -rf "$scr"; echo "LGX-DONE FAIL lez_bridge build"; return 1
    fi
    cp -L "$scr"/result-module/*.lgx "$WORK/out/"
    if ! (cd "$scr/lez_bridge_ui" && nix build .#lgx-portable --override-input lez_bridge "path:$scr/lez_bridge" -o "$scr/result-ui"); then
      rm -rf "$scr"; echo "LGX-DONE FAIL lez_bridge_ui build"; return 1
    fi
    cp -L "$scr"/result-ui/*.lgx "$WORK/out/"
    nix path-info "$scr/result-module" "$scr/result-ui" 2>/dev/null | sed 's/^/store: /'
    rm -rf "$scr"
  fi
  chmod u+w "$WORK/out"/*.lgx
  local n=0 f
  for f in "$WORK/out"/*.lgx; do
    n=$((n + 1))
    echo "$(basename "$f"): $(lgx_field "$f" name) $(lgx_field "$f" version), variants $(lgx_field "$f" variants)"
    lgx_field "$f" variants | grep -q linux-amd64 || { echo "LGX-DONE FAIL $(basename "$f") has no linux-amd64 variant"; return 1; }
  done
  (cd "$WORK/out" && sha256sum *.lgx | tee SHA256SUMS)
  [ "$n" = 2 ] && echo "LGX-DONE ok $(cd "$WORK/out" && ls *.lgx | tr '\n' ' ')" || { echo "LGX-DONE FAIL ($n lgx in out/)"; return 1; }
}

# -------------------------------------------------------------------------------------------------------- tools
nix_out() {  # nix_out <link name> <installable...>: build, keep a GC root at $WORK/tools/<link>, print the store path
  local link=$WORK/tools/$1; shift
  nix build "$@" -o "$link" >&2 || return 1
  readlink -f "$link"
}
step_tools() {
  local p ok=1
  p=${BASECAMP_BUNDLE:-}; [ -n "$p" ] || p=$(nix_out basecamp "$BASECAMP_FLAKE#bin-bundle-dir-inspector") || ok=0
  p=$(readlink -f "$p"); [ -x "$p/bin/LogosBasecamp" ] || { echo "no bin/LogosBasecamp in $p"; ok=0; }
  tools_set BASECAMP_BUNDLE "$p"; log "Basecamp bundle: $p"
  p=${QT_MCP:-}; [ -n "$p" ] || p=$(nix_out qt-mcp "$BASECAMP_FLAKE#logos-qt-mcp") || ok=0
  p=$(readlink -f "$p"); [ -f "$p/test-framework/framework.mjs" ] || { echo "no test-framework/framework.mjs in $p"; ok=0; }
  tools_set QT_MCP "$p"; log "inspector framework: $p"
  p=${SWAY_BIN:-}; if [ -z "$p" ]; then p=$(nix_out sway "$SWAY_FLAKE") && p=$p/bin/sway || ok=0; fi
  p=$(readlink -f "$p"); [ -x "$p" ] || { echo "no sway at $p"; ok=0; }
  tools_set SWAY_BIN "$p"; log "sway: $p"
  # wtype presses real keys through the compositor (journey 73)
  p=${WTYPE:-}; if [ -z "$p" ]; then p=$(nix_out wtype "$WTYPE_FLAKE") && p=$p/bin/wtype || ok=0; fi
  p=$(readlink -f "$p"); [ -x "$p" ] || { echo "no wtype at $p"; ok=0; }
  tools_set WTYPE "$p"; log "wtype: $p"
  p=$NODE_HOST
  if [ "$(runtime)" = docker ]; then
    p=$(readlink -f "${p:-/nonexistent}")
    case "$p" in /nix/store/*) ;; *) p=$(nix_out node --inputs-from "$BASECAMP_FLAKE" nixpkgs#nodejs_22) && p=$p/bin/node || ok=0 ;; esac
  fi
  [ -x "$p" ] || { echo "no node ($p)"; ok=0; }
  tools_set NODE "$p"; log "node: $p ($("$p" --version 2>/dev/null))"
  mkdir -p "$WORK/deps"; rm -f "$WORK/deps"/*.lgx
  if [ -n "${ETH_RPC_LGX:-}" ]; then
    cp "$ETH_RPC_LGX" "$WORK/deps/" || ok=0
  else
    curl -fsSL --retry 3 -o "$WORK/deps/eth_rpc_module.lgx.part" "$ETH_RPC_URL" || { echo "cannot download $ETH_RPC_URL"; ok=0; }
    if [ "$(sha256sum "$WORK/deps/eth_rpc_module.lgx.part" 2>/dev/null | cut -c1-64)" = "$ETH_RPC_SHA256" ]; then
      mv "$WORK/deps/eth_rpc_module.lgx.part" "$WORK/deps/$(basename "$ETH_RPC_URL")"
    else
      echo "eth_rpc_module download does not match sha256 $ETH_RPC_SHA256"; rm -f "$WORK/deps/eth_rpc_module.lgx.part"; ok=0
    fi
  fi
  for p in "$WORK/deps"/*.lgx; do
    [ -f "$p" ] || continue
    log "dependency $(basename "$p"): $(lgx_field "$p" name) $(lgx_field "$p" version), variants $(lgx_field "$p" variants), sha256 $(sha256sum "$p" | cut -c1-64)"
  done
  [ $ok = 1 ] && echo "TOOLS-DONE ok" || { echo "TOOLS-DONE FAIL"; return 1; }
}

# ------------------------------------------------------------------------------------------------------ runtime
glibc_ok() {  # the portable bundle needs glibc >= 2.38
  local v; v=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $2}')
  [ -n "$v" ] && [ "$(printf '%s\n2.38\n' "$v" | sort -V | sed -n 1p)" = 2.38 ]
}
runtime() {
  case "${RUNTIME:-auto}" in
    host|docker) echo "$RUNTIME" ;;
    auto) if glibc_ok; then echo host; else echo docker; fi ;;
    *) die "RUNTIME must be host, docker or auto" ;;
  esac
}
dockerfile() { cat <<'EOF'
# Ubuntu 24.04 userspace (glibc 2.39) for the portable Basecamp bundle; /nix is mounted read-only at run time.
FROM ubuntu:24.04
ARG UID=1000
ARG GID=1000
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      libopengl0 libvulkan1 libegl1 libgl1 libglx-mesa0 libgles2 libfontconfig1 libfreetype6 \
      libxkbcommon0 libdbus-1-3 dbus iproute2 procps python3 curl ca-certificates tini \
      fonts-dejavu-core libharfbuzz0b libfribidi0 \
 && rm -rf /var/lib/apt/lists/*
RUN (userdel -r ubuntu 2>/dev/null || true) && (getent group "$GID" >/dev/null || groupadd -g "$GID" runner) \
 && useradd -u "$UID" -g "$GID" -M -d /work/container-home -s /bin/bash runner
ENTRYPOINT ["/usr/bin/tini", "--"]
EOF
}
container_up() {
  command -v docker >/dev/null || die "RUNTIME=docker needs docker"
  if ! docker image inspect "$DOCKER_IMAGE" >/dev/null 2>&1; then
    log "building image $DOCKER_IMAGE"
    dockerfile | docker build -q -t "$DOCKER_IMAGE" --build-arg UID="$UID_" --build-arg GID="$GID_" - || die "image build failed"
  fi
  if docker container inspect "$CONTAINER" >/dev/null 2>&1; then
    [ "$(docker container inspect -f '{{index .Config.Labels "lez-bridge-journeys"}}' "$CONTAINER")" = "$WORK" ] \
      || die "a container named $CONTAINER exists and is not this run's; set CONTAINER"
    docker rm -f "$CONTAINER" >/dev/null
  fi
  local node; node=$(tools_get NODE); [ -n "$node" ] || die "run the tools step first"
  mkdir -p "$WORK/container-home"
  cp "$SELF" "$WORK/.run-journeys-linux.sh"
  docker run -d --name "$CONTAINER" --label "lez-bridge-journeys=$WORK" -u "$UID_:$GID_" \
    -e HOME=/work/container-home -e LANG=C.UTF-8 -e PATH="$(dirname "$node"):/usr/local/bin:/usr/bin:/bin" \
    -v /nix:/nix:ro -v "$WORK:/work" -v "$SRC:/src:ro" -v "$KIT:/kit:ro" -w /work \
    "$DOCKER_IMAGE" sleep infinity >/dev/null || die "cannot start container $CONTAINER"
  log "container $CONTAINER up ($DOCKER_IMAGE, glibc $(docker exec "$CONTAINER" getconf GNU_LIBC_VERSION | awk '{print $2}'))"
}
container_down() {
  [ "${KEEP_CONTAINER:-0}" = 1 ] && { log "keeping container $CONTAINER"; return; }
  docker rm -f "$CONTAINER" >/dev/null 2>&1 && log "container $CONTAINER removed"
}
inner() {  # inner <step>: run a Basecamp step in the runtime
  if [ "$(runtime)" = docker ]; then
    docker exec -e JOURNEYS="${JOURNEYS:-}" -e LBJ_INNER=1 -e WORK=/work -e KIT=/kit -e PORT="$PORT" -e START_TIMEOUT="$START_TIMEOUT" \
      "$CONTAINER" bash /work/.run-journeys-linux.sh /src "$1"
  else
    LBJ_INNER=1 WORK="$WORK" KIT="$KIT" PORT="$PORT" START_TIMEOUT="$START_TIMEOUT" bash "$SELF" "$SRC" "$1"
  fi
}
sway_down() {  # RUNTIME=host: stop the headless sway the kit started for this work folder (exact command line only)
  local sway conf p; sway=$(tools_get SWAY_BIN); conf=$WORK/headless/headless-ui/sway.conf
  [ -n "$sway" ] || return 0
  for p in $(ps -eo pid=,args= | awk -v a="$sway" -v b="$conf" 'BEGIN { d = a " -c " b } { i = index($0, d); if (i > 0 && substr($0, i + length(d)) == "") print $1 }'); do
    kill "$p" 2>/dev/null && log "stopped sway ($p)"
  done
}
runtime_up() { if [ "$(runtime)" = docker ]; then container_up; trap container_down EXIT; else trap sway_down EXIT; fi; }

# --------------------------------------------------------------------- Basecamp runs (inside the runtime only)
inner_env() {
  local v
  for v in BASECAMP_BUNDLE QT_MCP SWAY_BIN NODE; do
    [ -n "$(tools_get $v)" ] || die "no $v in $WORK/tools/env: run the tools step first"
  done
  NODE=$(tools_get NODE)
  export HEADLESS_ROOT=$WORK/headless BIN=$(tools_get BASECAMP_BUNDLE)/bin/LogosBasecamp SWAY_BIN=$(tools_get SWAY_BIN)
  export PORT QML_INSPECTOR_PORT=$PORT JOURNEY_PORT=$PORT
  export LOGOS_INSPECTOR_FRAMEWORK=$(tools_get QT_MCP)/test-framework/framework.mjs
  export BASECAMP_HEADLESS_CONFIG=/dev/null TMPDIR=$WORK/tmp WTYPE=$(tools_get WTYPE)
  mkdir -p "$TMPDIR" "$HEADLESS_ROOT"
}
port_up() { ss -ltn 2>/dev/null | grep -q ":$PORT "; }
# The run's processes: the app ("--user-dir <R>/user") and its module hosts (paths under <R>/user/). The flag and the
# dir reach awk separately, so awk never matches its own command line.
run_pids() {
  local R=$HEADLESS_ROOT/headless-ui-runs/$1
  ps -eo pid=,args= | awk -v flag="--user-dir" -v dir="$R/user" -v me="$$" '
    BEGIN { d = flag " " dir; s = dir "/" }
    $1 == me { next }
    { i = index($0, d); if (i > 0) { c = substr($0, i + length(d), 1); if (c == "" || c == " ") { print $1; next } } }
    index($0, s) > 0 { print $1 }'
}
bc_stop() {  # bc_stop <RUN> [term]: the kit's stop, then any module host it left behind
  local p
  RUN=$1 bash "$KIT/bc-run.sh" "${2:-stop}" >/dev/null 2>&1
  for p in $(run_pids "$1"); do kill -TERM "$p" 2>/dev/null; done
  sleep 1
  for p in $(run_pids "$1"); do kill -9 "$p" 2>/dev/null; done
}
bc_start() {  # bc_start <RUN> <home> [profile user dir]: the kit's start with HOME (and XDG_DATA_HOME) set to <home>
  local run=$1 home=$2 prof=${3:-} rc i
  if [ -n "$prof" ]; then export PROFILE=$prof; else unset PROFILE; fi
  RUN=$run ENV="HOME=$home XDG_DATA_HOME=$home/.local/share" bash "$KIT/bc-run.sh" start; rc=$?
  # The kit waits 60 s; a slow box can take longer. Wait on while the app is still running.
  if [ $rc != 0 ]; then
    for i in $(seq 1 "$START_TIMEOUT"); do
      port_up && break
      [ -n "$(run_pids "$run")" ] || break
      sleep 1
    done
    port_up && { echo "up after a slow start: RUN=$run port=$PORT"; rc=0; }
  fi
  return $rc
}

step_setup() {
  inner_env
  ls "$WORK/out"/*.lgx >/dev/null 2>&1 || { echo "SETUP-DONE FAIL no lgx in $WORK/out (run lgx first)"; return 1; }
  local RUN=brj-setup R H mod ui deps v1 v2 v3
  R=$HEADLESS_ROOT/headless-ui-runs/$RUN; H=$WORK/homes/setup
  mkdir -p "$WORK/setup"; write_installer > "$WORK/setup/pm-install.mjs"
  bc_stop $RUN term; rm -rf "$R" "$H"; mkdir -p "$H"
  # Start past onboarding, as a user who finished it. A fresh Basecamp 0.4.2 cannot check who signed a package until
  # onboarding has picked where downloads come from, so it refuses a signed package (the catalog's eth_rpc_module)
  # with "Basecamp is still checking who signed it". A profile that already has modules skips onboarding by itself,
  # so the journeys are not affected.
  rm -rf "$WORK/setup/seed-user"; mkdir -p "$WORK/setup/seed-user"
  printf '[onboarding]\ncompleted=true\n' > "$WORK/setup/seed-user/onboarding.ini"
  bc_start $RUN "$H" "$WORK/setup/seed-user" || { echo "SETUP-DONE FAIL Basecamp did not start (see $R/run.log)"; return 1; }
  sleep 8
  "$NODE" "$KIT/ui.mjs" "shot:$WORK/setup/first-start.png" >/dev/null 2>&1
  "$NODE" "$KIT/ui.mjs" obj:sidebar.section.2 >/dev/null 2>&1; sleep 5
  mod=$(ls "$WORK/out"/*.lgx | grep -v lez_bridge_ui | sed -n 1p); ui=$(ls "$WORK/out"/*lez_bridge_ui*.lgx | sed -n 1p)
  deps=$(ls "$WORK/deps"/*.lgx 2>/dev/null | paste -sd, -)
  "$NODE" "$WORK/setup/pm-install.mjs" --local "${deps:+$deps,}$mod,$ui" 2>&1 | cut -c1-240
  "$NODE" "$KIT/ui.mjs" "shot:$WORK/setup/installed.png" >/dev/null 2>&1
  bc_stop $RUN term
  ver() { "$NODE" -e 'try{console.log(JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).version)}catch{console.log("absent")}' "$1"; }
  v1=$(ver "$R/user/modules/lez_bridge/manifest.json"); v2=$(ver "$R/user/plugins/lez_bridge_ui/manifest.json")
  v3=$(ver "$R/user/modules/eth_rpc_module/manifest.json")
  echo "installed: lez_bridge $v1, lez_bridge_ui $v2, eth_rpc_module $v3"
  echo "what the setup run left (saved: user/ and HOME; config/ and cache/ are made fresh at every start):"
  (cd "$R" && find user/modules user/plugins -maxdepth 2 -name manifest.json; find config data -maxdepth 3 2>/dev/null; cd "$H" && find . -maxdepth 4 | sed 's|^\.|HOME|') | sort | sed 's/^/  /'
  rm -rf "$WORK/profile"; mkdir -p "$WORK/profile"
  cp -a "$R/user" "$WORK/profile/user"; rm -rf "$WORK/profile/user/logs"
  cp -a "$H" "$WORK/profile/home"; echo "$H" > "$WORK/profile/home-from"
  case "$v1$v2$v3" in
    *absent*) echo "SETUP-DONE FAIL lez_bridge=$v1 lez_bridge_ui=$v2 eth_rpc_module=$v3"; return 1 ;;
    *) echo "SETUP-DONE ok lez_bridge=$v1 lez_bridge_ui=$v2 eth_rpc_module=$v3 profile=$WORK/profile" ;;
  esac
}

# Installs local packages through the running Basecamp's Package Manager: for each file, ask, wait until that step's
# confirm button is enabled, press it, and wait until the package shows as installed at the file's version (or an
# error dialog appears). A port of the Mac job's pm-update.mjs --local.
write_installer() { cat <<'EOF'
// pm-install.mjs --local a.lgx,b.lgx (QML_INSPECTOR_PORT, LOGOS_INSPECTOR_FRAMEWORK from the environment)
import { execFileSync } from "node:child_process";
const { Inspector, App } = await import(process.env.LOGOS_INSPECTOR_FRAMEWORK);
const insp = new Inspector(); const app = new App(insp);
const arg = (k) => { const i = process.argv.indexOf(k); return i > 0 ? process.argv[i + 1].split(",").filter(Boolean) : []; };
const LOCAL = arg("--local");
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a);
const ev = async (id, js) => { const r = await insp.send("evaluate", id ? { objectId: id, expression: js } : { expression: js }); if (r.error) throw new Error(r.error); return r.result; };
const byName = async (n) => ((await app.findByProperty("objectName", n)).matches || []).map((m) => m.id);
const ON = "(function(){ return this.visible === true && !(this.Window && this.Window.window && this.Window.window.visibility === 0) }).call(this)";
const storeId = async () => (await byName("pmui.installLocalDialog"))[0];
const S = async (js) => ev(await storeId(), js);
const visibleIn = async (n) => { for (const id of await byName(n)) { try { if ((await ev(id, ON)) === true) return id; } catch {} } return null; };
const text = async (n) => { const id = (await visibleIn(n)) || (await byName(n))[0]; if (!id) return ""; try { return String(await ev(id, "String(text)")).replace(/\s+/g, " ").slice(0, 240); } catch { return ""; } };
async function openDialog() {
  for (const mode of ["installError", "upgradeCascade", "installGate", "missingDeps", "unloadCascade"]) {
    const id = await visibleIn(`confirmationDialog.${mode}.confirm`); if (id) return { mode, id };
  }
  return null;
}
async function clearDialogs() {
  for (let k = 0; k < 5; k++) {
    const d = await openDialog(); if (!d) return;
    log("   leftover dialog", d.mode, "|", await text("confirmationDialog.body"), "|", await text(`confirmationDialog.${d.mode}.message`));
    await ev(d.id, "(this.clicked(), true)"); await sleep(1500);
  }
}
async function rows() {
  return JSON.parse(await S("(function(){ store.setInstallStateFilter(0); store.setPageSize(100); var m=store.packagesModel, ids=store.packageRoleIds, out=[]; for (var i=0;i<m.rowCount();i++){ out.push({i:i, name:m.data(m.index(i,0),ids.name), inst:m.data(m.index(i,0),ids.isInstalled), v:m.data(m.index(i,0),ids.installedVersion)}) } return JSON.stringify(out) })()"));
}
const lgxInfo = (f) => { const m = JSON.parse(execFileSync("tar", ["-xzOf", f, "manifest.json"]).toString()); return { name: m.name, version: m.version }; };
async function step(label, ask, name, version) {
  await clearDialogs();
  await ask();
  let pressed = false; const t0 = Date.now();
  while (Date.now() - t0 < 15 * 60000) {
    const d = await openDialog();
    if (d && d.mode === "installError") {
      const why = `${await text("confirmationDialog.body")} | ${await text("confirmationDialog.installError.message")}`;
      await ev(d.id, "(this.clicked(), true)"); return "ERROR: " + why;
    }
    if (d && !pressed) {
      // Press it as a person would: only once it is enabled. Basecamp holds the button while it checks who signed
      // the package (a signed package takes a moment; clicked() itself would go through and be refused).
      const t1 = Date.now(); let en = false;
      while (Date.now() - t1 < 180000) { try { en = (await ev(d.id, "this.enabled === true")) === true; } catch {} if (en) break; await sleep(1000); }
      log(`   ${label}: ${d.mode}${en ? "" : " (confirm still disabled after 180 s)"} | ${await text("confirmationDialog.body")}`);
      await ev(d.id, "(this.clicked(), true)"); pressed = true;
    }
    const r = (await rows()).find((x) => x.name === name);
    if (r && r.inst && r.v === version) return "ok";
    await sleep(3000);
  }
  return pressed ? "TIMEOUT after 15 min" : "TIMEOUT: no dialog appeared";
}
let failed = 0;
try {
  for (let i = 0; i < 60 && !(await storeId()); i++) await sleep(2000);
  if (!(await storeId())) throw new Error("Package Manager not loaded");
  for (let i = 0; i < 90 && (await S("store.isLoading")) !== false; i++) await sleep(2000);
  await sleep(15000); // let the signature check settle
  for (const f of LOCAL) {
    const { name, version } = lgxInfo(f);
    let res = "";
    for (let attempt = 1; attempt <= 4; attempt++) {
      res = await step(`local ${name} ${version}`, () => S(`(store.installLocalPackage("file://${f}"), "asked")`), name, version);
      log("local", name, version, "attempt", attempt, "->", res);
      if (res === "ok") break;
      await sleep(15000 * attempt);
    }
    if (res !== "ok") failed++;
  }
  await clearDialogs();
  log("FINAL");
  for (const r of await rows()) if (r.inst) log(` ${r.name} ${r.v}`);
} catch (e) { log("ERROR", e.message); failed++; }
insp.disconnect();
process.exitCode = failed ? 1 : 0;
EOF
}

step_standin() {
  rm -rf "$WORK/standin"; mkdir -p "$WORK/standin"
  bash "$SRC/journeys/fake/names-stand-in/build.sh" "$WORK/standin" || { echo "STANDIN-DONE FAIL build"; return 1; }
}
step_save_names() {  # the saved profile plus the stand-in wallet, installed through the Package Manager
  inner_env
  [ -d "$WORK/profile/user" ] || { echo "STANDIN-DONE FAIL no profile (run setup first)"; return 1; }
  local RUN=brj-names R H from; R=$HEADLESS_ROOT/headless-ui-runs/$RUN; H=$WORK/homes/names; from=$(cat "$WORK/profile/home-from")
  bc_stop $RUN term; rm -rf "$R" "$H"; cp -a "$WORK/profile/home" "$H"; write_installer > "$WORK/setup/pm-install.mjs"
  bc_start $RUN "$H" "$WORK/profile/user" || { echo "STANDIN-DONE FAIL Basecamp did not start"; return 1; }
  sleep 8; "$NODE" "$KIT/ui.mjs" obj:sidebar.section.2 >/dev/null 2>&1; sleep 5
  "$NODE" "$WORK/setup/pm-install.mjs" --local "$(ls "$WORK/standin"/*.lgx | sed -n 1p)" 2>&1 | cut -c1-240
  bc_stop $RUN term
  [ -f "$R/user/modules/names/manifest.json" ] || { echo "STANDIN-DONE FAIL not installed"; return 1; }
  rm -rf "$WORK/profile-names"; mkdir -p "$WORK/profile-names"; cp -a "$R/user" "$WORK/profile-names/user"; rm -rf "$WORK/profile-names/user/logs"
  cp -a "$H" "$WORK/profile-names/home"; echo "$from" > "$WORK/profile-names/home-from"; echo "STANDIN-DONE ok"
}

step_fake() {
  inner_env
  [ -d "$WORK/profile-names/user" ] || { echo "FAKE-DONE FAIL no profile with the stand-in wallet (run standin first)"; return 1; }
  local JD=$SRC/journeys RES j n name P H C R RUN BP rc q secs why pass=0 fail=0 list FK=$WORK/fakekit; export FAKE_BACKEND_PORT=${FAKE_BACKEND_PORT:-3899}
  rm -rf "$FK"; cp -a "$KIT" "$FK"; chmod -R u+w "$FK"; cp "$JD/kit/journey.mjs" "$FK/journey.mjs"
  RES=$WORK/results/fake-$(date -u +%m%d-%H%M%S); mkdir -p "$RES"; ln -sfn "$(basename "$RES")" "$WORK/results/latest-fake"; : > "$RES/SUMMARY.txt"
  list=${JOURNEYS:-$(cd "$JD/fake" && grep -L -E '^# helper: (real|beside)' *.journey | sed 's/.journey$//')}
  for n in $list; do
    case $n in live/*) j=$JD/$n.journey ;; *) j=$JD/fake/$n.journey ;; esac
    name=$(basename "$n"); RUN=brf-$name; R=$HEADLESS_ROOT/headless-ui-runs/$RUN; H=$WORK/homes/f-$name
    P=$WORK/profile-names; grep -q '^# *wallet: *none' "$j" && P=$WORK/profile
    rm -rf "$H"; cp -a "$P/home" "$H"; chmod -R u+w "$H"; C=$H/.config/logos-lez-bridge; mkdir -p "$C"
    "$NODE" - "$JD/fake/deployment.json" "$C/config.json" "$j" "$WORK/tmp/f-$name.journey" "$JD/fake/helper.mjs" <<'JS'
const fs = require("fs"), path = require("path"), [dep, cfg, j, out, helper] = process.argv.slice(2), port = process.env.FAKE_BACKEND_PORT;
const src = fs.readFileSync(j, "utf8"), here = path.dirname(j), get = (re) => (re.exec(src) || [])[1];
fs.writeFileSync(out, src.replace(/^include (\S+)$/gm, (_, f) => fs.readFileSync(path.join(here, f), "utf8").trimEnd()));
let d = JSON.parse(fs.readFileSync(dep, "utf8").replaceAll("127.0.0.1:3899", "127.0.0.1:" + port)); const more = get(/^# *deployment: *(.+)$/m); if (more) Object.assign(d, JSON.parse(more));
fs.writeFileSync(cfg + ".deployment", JSON.stringify(d));
const kept = get(/^# *positions: *(\S+)$/m); if (kept) fs.copyFileSync(path.join(here, kept), path.join(path.dirname(cfg), "positions.json")); // stored deposits: public seeds
const real = get(/^# *real chains: *(\S+)$/m); fs.rmSync(cfg, { force: true });
if (real === "built-in") process.exit(0); // a fresh install: no settings at all
if (real) { d = JSON.parse(fs.readFileSync(path.join(here, real), "utf8")); fs.writeFileSync(cfg, JSON.stringify({ deployment: d, sequencer: d.lez_rpc, eth_source: "rpc", wallet: "names" })); process.exit(0); }
const h = get(/^# *helper: *(\S+)/m) || "yes", once = cfg + ".helper-once"; fs.rmSync(once, { force: true });
const run = h === "none" ? [] : [...(h === "fails" ? ["/usr/bin/env", "HELPER_FAIL_ONCE=" + once] : []), process.execPath, helper];
const u = { [d.chain_id]: `http://127.0.0.1:${port}/eth` };
fs.writeFileSync(cfg, JSON.stringify({ deployment: d, sequencer: d.lez_rpc, eth_rpc: u, eth_proof_rpc: u, eth_source: "rpc", wallet: "names", release_prover: run }));
JS
    "$NODE" "$JD/fake/backend.mjs" "$C/config.json.deployment" "$FAKE_BACKEND_PORT" > "$RES/$name.backend.log" 2>&1 & BP=$!
    bc_stop "$RUN"; q=0
    if bc_start "$RUN" "$H" "$P/user" > "$RES/$name.start.log" 2>&1; then
      sleep 3; ln -sfn "$H" "$R/home"
      bash "$KIT/resize.sh" "$RUN" $(sed -n 's/^# *size: *//p' "$j" | sed -n 1p | grep . || echo 1280 800) >> "$RES/$name.start.log" 2>&1
      ENV="HOME=$H XDG_DATA_HOME=$H/.local/share" env $(bash "$KIT/sway-up.sh" "$HEADLESS_ROOT/headless-ui") "$NODE" "$FK/journey.mjs" "$WORK/tmp/f-$name.journey" --out "$RES" --run "$RUN" > "$RES/$name.log" 2>&1; rc=$?
      q=$(grep -cE "Failed to (compile|load)|\.qml:[0-9]+.*(Error|TypeError|ReferenceError)|is not a type" "$R/run.log" 2>/dev/null)
      grep -E "\.qml:[0-9]+|TypeError|ReferenceError|lez_bridge|crashed|signal [0-9]" "$R/run.log" 2>/dev/null | tail -200 > "$RES/$name.qml-log.txt"
    else rc=9; echo "did not start" > "$RES/$name.log"; fi
    bc_stop "$RUN"; kill "$BP" 2>/dev/null; wait "$BP" 2>/dev/null
    rm -rf "$R" "$H"
    secs=$(tail -1 "$RES/$name.log" | sed -n 's/.* in \([0-9.]*\) s$/\1/p')
    if [ $rc = 0 ] && [ "${q:-0}" = 0 ]; then pass=$((pass + 1)); echo "PASS  $name  ${secs}s" | tee -a "$RES/SUMMARY.txt"
    else fail=$((fail + 1)); why=$(grep -m1 -A1 '^FAIL' "$RES/$name.log" | tail -1 | sed 's/^ *//' | cut -c1-240); echo "FAIL  $name  ${secs}s  $why qml-errors=${q:-0}" | tee -a "$RES/SUMMARY.txt"; fi
  done
  [ $fail = 0 ] && echo "FAKE-DONE ok pass=$pass fail=0 (results: $RES)" || { echo "FAKE-DONE FAIL pass=$pass fail=$fail (results: $RES)"; return 1; }
}

step_journeys() {
  inner_env
  [ -d "$WORK/profile/user" ] || { echo "JOURNEYS-DONE FAIL no profile (run setup first)"; return 1; }
  local JD=$SRC/journeys RES j name size seed blk bf bn H R rc qerr secs why from total=0 pass=0 fail=0 rows=()
  ls "$JD"/*.journey >/dev/null 2>&1 || { echo "JOURNEYS-DONE FAIL no journeys in $JD"; return 1; }
  RES=$WORK/results/$(date -u +%m%d-%H%M%S); mkdir -p "$RES"; ln -sfn "$(basename "$RES")" "$WORK/results/latest"
  from=$(cat "$WORK/profile/home-from")
  for j in "$JD"/*.journey; do
    name=$(basename "$j" .journey); total=$((total + 1))
    size=$(sed -n 's/^# *size: *//p' "$j" | sed -n 1p); [ -n "$size" ] || size="1280 800"
    seed=$(sed -n 's/^# *seed-positions: *//p' "$j" | sed -n 1p)
    blk=$(sed -n 's/^# *seed-lez-blocks: *//p' "$j" | sed -n 1p)
    # Its own HOME: a fresh copy of the setup HOME, with the setup run's path in its .config text files rewritten.
    H=$WORK/homes/$name; rm -rf "$H"; cp -a "$WORK/profile/home" "$H"; chmod -R u+w "$H"
    if [ -d "$H/.config" ]; then
      grep -rlF --exclude-dir=bin "$from" "$H/.config" 2>/dev/null | while IFS= read -r f; do
        FROM="$from" TO="$H" perl -pi -e 's/\Q$ENV{FROM}\E/$ENV{TO}/g' "$f"
      done
    fi
    if [ -n "$seed" ]; then
      if [ ! -f "$JD/$seed" ] || grep -q -E '"secret": *"[^"]' "$JD/$seed"; then
        rows+=("FAIL  $name  (seed $seed missing or holds a secret)"); fail=$((fail + 1)); continue
      fi
      mkdir -p "$H/.config/logos-lez-bridge"; install -m 600 "$JD/$seed" "$H/.config/logos-lez-bridge/positions.json"
    fi
    if [ -n "$blk" ]; then
      bf=${blk%% *}; bn=${blk#* }
      case "$bn" in ""|*/*|.*|"$bf") rows+=("FAIL  $name  (seed-lez-blocks needs a file and a plain cache name)"); fail=$((fail + 1)); continue ;; esac
      if [ ! -f "$JD/$bf" ] || grep -q -i -E 'secret|password|claim_key|mnemonic' "$JD/$bf"; then
        rows+=("FAIL  $name  (seed $bf missing or not public)"); fail=$((fail + 1)); continue
      fi
      mkdir -p "$H/.config/logos-lez-bridge/lez-blocks"; install -m 600 "$JD/$bf" "$H/.config/logos-lez-bridge/lez-blocks/$bn"
    fi
    local RUN=brj-$name; R=$HEADLESS_ROOT/headless-ui-runs/$RUN
    bc_stop "$RUN"
    if ! bc_start "$RUN" "$H" "$WORK/profile/user" > "$RES/$name.start.log" 2>&1; then
      bc_stop "$RUN"; rows+=("FAIL  $name  (did not start: $name.start.log)"); fail=$((fail + 1)); continue
    fi
    sleep 3
    bash "$KIT/resize.sh" "$RUN" $size >> "$RES/$name.start.log" 2>&1 || echo "resize to $size not confirmed" >> "$RES/$name.start.log"
    env -u LEE_WALLET_PASSWORD "$NODE" "$KIT/journey.mjs" "$j" --out "$RES" --run "$RUN" > "$RES/$name.log" 2>&1; rc=$?
    # QML errors during the journey count as a failure too (the Mac job's rule).
    qerr=$(grep -cE "Failed to (compile|load)|\.qml:[0-9]+.*(Error|TypeError|ReferenceError)|is not a type" "$R/run.log" 2>/dev/null)
    grep -E "qml|QML|lez_bridge|TypeError|ReferenceError|Binding loop" "$R/run.log" 2>/dev/null \
      | grep -v -i -E "secret|password|claim_key|seed" | tail -200 > "$RES/$name.qml-log.txt"
    grep -c -E "signal 4|SIGILL|Illegal instruction|crashed|exited with code" "$R/run.log" 2>/dev/null | sed "s/^/module-host crash lines in run.log: /" >> "$RES/$name.start.log"
    bc_stop "$RUN"
    secs=$(tail -1 "$RES/$name.log" | sed -n 's/.* in \([0-9.]*\) s$/\1/p')
    if [ $rc -eq 0 ] && [ "${qerr:-0}" = 0 ]; then rows+=("PASS  $name  ${secs}s"); pass=$((pass + 1))
    else
      fail=$((fail + 1))
      why=$(grep -m1 -A1 '^FAIL' "$RES/$name.log" | tail -1 | sed 's/^ *//' | cut -c1-160)
      [ "${qerr:-0}" != 0 ] && why="$why${why:+; }$qerr QML error line(s) in run.log"
      rows+=("FAIL  $name  ${secs}s  $why")
    fi
  done
  printf '%s\n' "${rows[@]}" | tee "$RES/SUMMARY.txt"
  echo "$pass/$total journeys passed (results: $RES)"
  if [ $fail = 0 ] && [ $((pass + fail)) = "$total" ]; then echo "JOURNEYS-DONE ok pass=$pass fail=$fail"
  else echo "JOURNEYS-DONE FAIL pass=$pass fail=$((total - pass))"; return 1; fi
}

# ------------------------------------------------------------------------------------------------------- main
if [ "$INNER" = 1 ]; then
  case "$STEP" in
    setup) step_setup ;;
    journeys) step_journeys ;;
    save-names) step_save_names ;;
    fake) step_fake ;;
    *) die "inside the runtime only setup, journeys, save-names and fake run" ;;
  esac
  exit $?
fi

run_step() {  # run_step <step>: one step, its output in $WORK/logs/<step>.log, its exit status kept
  local s=$1 rc
  log "== $s"
  case "$s" in
    lgx) step_lgx ;;
    tools) step_tools ;;
    standin) step_standin ;;
    setup|journeys|save-names|fake) inner "$s" ;;
  esac 2>&1 | tee "$WORK/logs/$s.log"
  rc=${PIPESTATUS[0]}
  return "$rc"
}
T0=$(date +%s)
log "run-journeys-linux.sh $STEP: modules $SRC, work $WORK, runtime $(runtime), $(uname -sm)"
case "$STEP" in
  lgx|tools) run_step "$STEP"; rc=$? ;;
  setup|journeys|fake)
    runtime_up
    run_step "$STEP"; rc=$? ;;
  standin)
    run_step standin && { runtime_up; run_step save-names; }; rc=$? ;;
  all)
    rc=0; rm -f "$WORK/logs/journeys.log"
    for s in lgx tools; do run_step $s || { rc=1; break; }; done
    if [ $rc = 0 ]; then
      runtime_up
      run_step setup || rc=1
      [ $rc = 0 ] && { run_step journeys || rc=1; }
    fi
    grep -h -E "^JOURNEYS-DONE" "$WORK/logs/journeys.log" 2>/dev/null | tail -1 | grep -q . \
      || echo "JOURNEYS-DONE FAIL pass=0 fail=$(ls "$SRC/journeys"/*.journey 2>/dev/null | wc -l | tr -d ' ') (stopped before the journeys: see $WORK/logs/)"
    ;;
esac
log "took $(( $(date +%s) - T0 )) s"
exit $rc
