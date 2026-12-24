#!/bin/bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# OWNER-STARTED, on a Colab GPU runtime (x86-64 Linux, NVIDIA GPU, no Docker): real proofs of the
# accredited route's guests and their Groth16 seals for the gate's verifier (RISC Zero 3.1.0,
# selector 0xe71e6620). Never run it on a Mac or the test machine; it never sends anything anywhere.
#
#   J=/content/job colab-prove.sh setup                apt (clang, time, CUDA 12.8, skopeo, umoci), rustup, rzup,
#                                                      RISC Zero's Groth16 prover image (by digest, through J/shim/docker)
#   J=… colab-prove.sh build                           l1sig host (CUDA 12.8), l1sig-witness, outbound_wrap (CPU)
#   J=… colab-prove.sh aux WITNESS.json NAME           witness -> borsh -> aux guest, proved -> Groth16 -> verified
#   J=… colab-prove.sh update STATE BLOCKS TO W.bin NAME   the update guest over BLOCKS (state tip+1..TO), same
#
# Layout under J: src/ = this repository's lez-bridge/ folder; shim/docker = scripts/repro-chroot/docker (the
# Groth16 step runs RISC Zero's prover image with it: a Colab runtime cannot start containers); elf/ = the guest ELFs to prove
# (outbound_guest_l1sig.bin, l1sig_aux_guest.bin: built elsewhere, ideally the reproducible build) and
# elf/ids.txt (UPDATE_IMAGE_ID=0x…, AUX_IMAGE_ID=0x…: the ids the gate and vault store). The guests are
# never built here (RISC0_SKIP_BUILD=1): a native guest build's id depends on its folder, and every proof
# runs `--elf` with `--image-id`, so a file whose computed id is not the pinned one is refused before
# anything runs. Results: J/out/NAME/{receipt.bin, proof.json, journal.hex, wrap/seal.hex, wrap/…}.
#
# The succinct proofs run on the GPU (CUDA 12.8, kernels for this GPU's arch; see cuda_env). The Groth16 step does
# not: risc0-groth16's GPU prover (sppark 0.1.16) stops with "an illegal memory access was encountered" on an L4
# (2026-12-21: CUDA 13.0 and 12.8 alike, sm_89 kernels, 5.7 of 23 GB in use), so outbound_wrap is built for the
# CPU: identity_p254 on the CPU, then RISC Zero's prover image (gnark), the one risc0-groth16 3.0.6 names, run by
# the chroot stand-in. About 2 minutes and 7.7 GB on the L4 runtime's 12 vCPU; its seal passed the Sepolia
# verifier 3.1.0 (read-only verify call, 2026-12-21). Proving needs RISC0_PROVER=local and RAYON_NUM_THREADS
# 1..=4 (outbound_host prove_gate).
set -euo pipefail
J=${J:-/content/job}; OUT=$J/out; C=/usr/local/cuda-12.8
# one target folder for the three builds (TARGET=…: reuse an earlier CUDA 12.8 build's compiled kernels)
TGT=${TARGET:-$J/target}; BIN=$TGT/release
# the CPU wrap: its own target folder (risc0-zkvm without cuda)
WTGT=${WRAP_TARGET:-$J/target-cpu}; WBIN=$WTGT/release
# RISC Zero's Groth16 prover image: the tag risc0-groth16 3.0.6 (prove/docker.rs) and outbound_wrap name, pinned
# here by the Docker Hub index digest it had on 2026-12-21 (linux/amd64 manifest sha256:49093ed1…)
G16_REPO=risczero/risc0-groth16-prover G16_TAG=v2026-10-20.1
G16_DIGEST=sha256:e8c2068fb34bbc41447255aa980a89cbb7d6e5a80c0d66041264431f2a955e47
shim_env() {
  [ -x "$J/shim/docker" ] || { echo "colab-prove: no $J/shim/docker (copy scripts/repro-chroot/docker there)" >&2; exit 1; }
  export PATH=$J/shim:$HOME/.cargo/bin:$HOME/.risc0/bin:/usr/sbin:/usr/bin:/sbin:/bin DSHIM_HOME=$J/dshim
}
mkdir -p "$OUT"
log() { echo "[$(date -u +%H:%M:%S)] $*" | tee -a "$OUT/steps.log"; }
# Every CUDA kernel is built for this runtime's GPU (CUDA_SM=89 on an L4; read from nvidia-smi). Without it the
# risc0 crates' `-arch=native` falls back to the toolkit default (sm_52 on 12.8) when libcuda (Colab:
# /usr/lib64-nvidia) is off the library path, and sppark passes no -arch at all; NVCC_APPEND_FLAGS reaches
# every nvcc call. `build` rebuilds the CUDA crates of a TARGET built for another arch (or unstamped).
# CUDA_LIBRARY_PATH (a toolkit root: find_cuda_helper appends lib64): cust_raw puts every /usr/local/cuda* folder on the link path after it, and
# /usr/local/cuda is the image's 13.0, whose cudart_static has no cudaGetDeviceProperties_v2 (12.x headers).
cuda_env() {
  export PATH=$HOME/.cargo/bin:$HOME/.risc0/bin:$C/bin:/usr/bin:/bin
  local drv=/usr/lib64-nvidia sm
  sm=${CUDA_SM:-$(nvidia-smi --query-gpu=compute_cap --format=csv,noheader 2>/dev/null | sed -n '1,1p' | tr -d ' .')}
  [[ "$sm" =~ ^[0-9]+$ ]] || { echo "colab-prove: no GPU arch (nvidia-smi gave '$sm'); set CUDA_SM, e.g. 89 for an L4" >&2; exit 1; }
  [ -d "$drv" ] || drv=
  export CUDA_PATH=$C CUDA_HOME=$C CUDA_ROOT=$C NVCC=$C/bin/nvcc LIBRARY_PATH=$C/lib64 LD_LIBRARY_PATH=$C/lib64${drv:+:$drv} \
    NVCC_APPEND_FLAGS=-arch=sm_$sm CUDA_LIBRARY_PATH=$C CARGO_TERM_COLOR=never
  [ "${1:-}" = build ] || return 0
  if [ -d "$TGT/release" ] && [ "$(cat "$TGT/.cuda-arch" 2>/dev/null)" != "sm_$sm" ]; then
    log "CUDA kernels in $TGT are not sm_$sm: rebuilding the CUDA crates"
    rm -rf "$TGT"/release/{build,.fingerprint}/{sppark,risc0-sys,risc0-groth16-sys,risc0-circuit-*-sys}-*
  fi
  mkdir -p "$TGT"; echo "sm_$sm" > "$TGT/.cuda-arch"
}
pin() { sed -n "s/^$1=//p" "$J/elf/ids.txt"; }
prove_env() { RISC0_PROVER=local RAYON_NUM_THREADS=4 "$@"; }

setup() {
  log "gpu: $(nvidia-smi --query-gpu=name,memory.total,driver_version --format=csv,noheader)"
  apt-get -qq update > /dev/null
  apt-get -qq install -y clang libclang-dev pkg-config libssl-dev time cuda-toolkit-12-8 skopeo umoci > "$OUT/apt.log" 2>&1 || { tail -5 "$OUT/apt.log"; exit 1; }
  log "nvcc: $($C/bin/nvcc --version | tail -1)"
  local tc; tc=$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$J/src/rust-toolchain.toml")
  [ -x "$HOME/.cargo/bin/rustup" ] || curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain "${tc:-stable}" > /dev/null
  [ -x "$HOME/.risc0/bin/rzup" ] || curl -sSL https://risczero.com/install | bash > /dev/null
  "$HOME/.risc0/bin/rzup" install risc0-groth16 2>&1 | tail -1
  (shim_env
   docker pull "docker.io/$G16_REPO@$G16_DIGEST" > "$OUT/g16-pull.log" 2>&1 || { tail -5 "$OUT/g16-pull.log"; exit 1; }
   docker tag "docker.io/$G16_REPO@$G16_DIGEST" "$G16_REPO:$G16_TAG") || exit 1
  log "setup done (rust ${tc:-stable}; Groth16 prover $G16_REPO:$G16_TAG = $G16_DIGEST)"
}

build() {
  cuda_env build
  # no --locked: the CUDA crates are not in the committed locks; cargo adds only the missing entries
  log "build l1sig host (cuda, RISC0_SKIP_BUILD=1)"
  (cd "$J/src/outbound-l1sig" && RISC0_SKIP_BUILD=1 CARGO_TARGET_DIR=$TGT cargo build --release -j "$(nproc)" --features risc0-zkvm/cuda) \
    > "$OUT/build-l1sig.log" 2>&1 || { tail -30 "$OUT/build-l1sig.log"; exit 1; }
  log "build l1sig-witness"
  (cd "$J/src/l1sig" && CARGO_TARGET_DIR=$TGT cargo build --release -j "$(nproc)" --features cli --bin l1sig-witness) \
    > "$OUT/build-witness.log" 2>&1 || { tail -30 "$OUT/build-witness.log"; exit 1; }
  log "build outbound_wrap (CPU)"
  (cd "$J/src/outbound/wrap" && CARGO_TARGET_DIR=$WTGT cargo build --release -j "$(nproc)") \
    > "$OUT/build-wrap.log" 2>&1 || { tail -30 "$OUT/build-wrap.log"; exit 1; }
  log "built"
}

# wrap NAME IMAGE_ID: DIR/receipt.bin (succinct) -> DIR/wrap (Groth16 seal), then both checked natively
wrap() {
  local d=$OUT/$1 id=$2
  log "$1: wrap to Groth16 (CPU; RISC Zero's prover image through the chroot stand-in)"
  (shim_env; RISC0_PROVER=local exec /usr/bin/time -v "$WBIN/outbound_wrap" wrap --receipt "$d/receipt.bin" --image-id "$id" --out "$d/wrap" \
    > "$d/wrap.log" 2> "$d/wrap.time") || { tail -8 "$d/wrap.log"; grep -v '^\s' "$d/wrap.time" | tail -4; log "$1: WRAP FAILED"; exit 1; }
  "$BIN/l1sig" verify --receipt "$d/wrap/groth16.bin" --image-id "$id" --journal "$d/journal.hex" | tee -a "$OUT/steps.log"
  log "$1: seal $(cut -c1-26 "$d/wrap/seal.hex")… ($(wc -c < "$d/wrap/seal.bin" | tr -d ' ') bytes); $(grep -E 'Elapsed|Maximum resident' "$d/wrap.time" | tr -s ' \t' ' ' | tr '\n' ';')"
}

aux() {
  cuda_env
  local w=$1 name=$2 id; id=$(pin AUX_IMAGE_ID); [ -n "$id" ] || { echo "no AUX_IMAGE_ID in $J/elf/ids.txt"; exit 1; }
  mkdir -p "$OUT/$name"
  "$BIN/l1sig-witness" borsh "$w" "$OUT/$name/input.bin" > /dev/null
  log "$name: prove the aux guest $id"
  prove_env /usr/bin/time -v "$BIN/l1sig" aux --input "$OUT/$name/input.bin" --elf "$J/elf/l1sig_aux_guest.bin" --image-id "$id" \
    --prove --out "$OUT/$name" > "$OUT/$name/prove.log" 2> "$OUT/$name/prove.time" || { tail -5 "$OUT/$name/prove.log"; grep -v '^\s' "$OUT/$name/prove.time" | tail -3; exit 1; }
  grep -E '^aux kind|^PROVED:' "$OUT/$name/prove.log" | tee -a "$OUT/steps.log"
  wrap "$name" "$id"
}

update() {
  cuda_env
  local state=$1 blocks=$2 to=$3 w=$4 name=$5 id; id=$(pin UPDATE_IMAGE_ID); [ -n "$id" ] || { echo "no UPDATE_IMAGE_ID in $J/elf/ids.txt"; exit 1; }
  mkdir -p "$OUT/$name"
  log "$name: prove the update guest $id to LEZ $to"
  prove_env /usr/bin/time -v "$BIN/l1sig" update --state "$state" --dir "$blocks" --to "$to" --witness "$w" \
    --elf "$J/elf/outbound_guest_l1sig.bin" --image-id "$id" --prove --out "$OUT/$name" > "$OUT/$name/prove.log" 2> "$OUT/$name/prove.time" \
    || { tail -5 "$OUT/$name/prove.log"; grep -v '^\s' "$OUT/$name/prove.time" | tail -3; exit 1; }
  grep -E '^l1sig update guest|^PROVED:' "$OUT/$name/prove.log" | cut -c1-200 | tee -a "$OUT/steps.log"
  wrap "$name" "$id"
}

case ${1:-} in
  setup) setup ;;
  build) build ;;
  aux) aux "$2" "$3" ;;
  update) update "$2" "$3" "$4" "$5" "$6" ;;
  *) sed -n '5,16p' "$0"; exit 2 ;;
esac
