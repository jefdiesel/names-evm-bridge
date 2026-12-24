#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Offline test of deploy.sh's programs phase on ROUTE=l1sig, the G2 start step, with --send: no network, no
# chain, no key. A fake Logos Blockchain node on loopback replays deploy/testdata/l1sig-checkpoint/ (real channel
# 0404 answers: LIB slot 6230942, newest final post LEZ 24363); CLI and HOST are stubs that log their calls and
# fail, so the phase stops at the token deploy and nothing past the start step runs.
#   1. CHECKPOINT_MSG unset, L1_NODE_URL set: G2_START=24363 (the newest final block) is recorded BEFORE any
#      deploy, and HOST last is never called.
#   2. The node unreachable: the phase dies before the token deploy and records no G2_START.
#   3. CHECKPOINT_MSG set (as the rehearsal does): G2_START is the LEZ tip from HOST last, as before.
#
#   bash deploy/test-deploy-l1sig-start.sh
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
FIX=$HERE/testdata/l1sig-checkpoint
W=$(mktemp -d "${TMPDIR:-/tmp}/l1sig-start.XXXXXX")
export PYTHONDONTWRITEBYTECODE=1
fails=0
ok() { echo "OK   $*"; }
bad() { echo "FAIL $*"; fails=$((fails + 1)); }

# the fake node: GET only, the fixture's files by path
python3 -I - "$FIX" "$W/port" > "$W/node.log" 2>&1 <<'PY' &
import http.server, os, sys, urllib.parse
fix, portfile = sys.argv[1:3]
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        u = urllib.parse.urlsplit(self.path)
        if u.path == "/cryptarchia/info":
            name = "info.json"
        elif u.path == "/cryptarchia/blocks":
            name = "blocks-" + u.query + ".json"
        elif u.path.startswith("/channel/"):
            name = "channel.json"
        else:
            name = None
        p = os.path.join(fix, name) if name else None
        if not p or not os.path.isfile(p):
            self.send_response(404); self.end_headers(); return
        body = open(p, "rb").read()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a):
        pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(portfile, "w").write(str(s.server_address[1]))
s.serve_forever()
PY
NODE=$!
trap 'kill $NODE 2>/dev/null; rm -rf "$W"' EXIT
for _ in $(seq 50); do [ -s "$W/port" ] && break; sleep 0.1; done
PORT=$(cat "$W/port")

# stubs: log every call; HOST last answers a tip; everything else fails (nothing past the start step may run)
mkdir -p "$W/bin"
cat > "$W/bin/stub" <<'SH'
#!/usr/bin/env bash
echo "$(basename "$0") $*" >> "$STUB_LOG"
[ "$(basename "$0")" = host ] && [ "${1:-}" = last ] && { echo 99999; exit 0; }
echo "stub: $(basename "$0") $1 refused (test)" >&2; exit 3
SH
chmod +x "$W/bin/stub"; ln -s stub "$W/bin/host"; ln -s stub "$W/bin/cli"
export STUB_LOG=$W/calls.log

env_file() {  # $1 = L1 node URL, $2 = CHECKPOINT_MSG
  cat <<EOF
TARGET=local
ETH_NETWORK=anvil
ROUTE=l1sig
ROOT_SOURCE=stand-in
LEZ_RPC=http://127.0.0.1:1
ETH_RPC=http://127.0.0.1:1
OP=11111111111111111111111111111111
OPW=$W/wallet
CLI=$W/bin/cli
HOST=$W/bin/host
L1_NODE_URL=$1
CHECKPOINT_MSG=$2
EOF
}
state() {  # what preflight records on this route (the channel id and the L1 fork digest)
  mkdir -p "$1"
  printf 'LEZ_CHAIN_ID=0x%s\nL1SIG_ERA=0x%s\n' "$(printf '04%.0s' $(seq 32))" \
    c0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf > "$1/ids.env"
}
run() {  # $1 = case name, $2 = node URL, $3 = CHECKPOINT_MSG
  env_file "$2" "$3" > "$W/$1.env"; state "$W/$1"; : > "$STUB_LOG"
  bash "$HERE/deploy.sh" --send --env "$W/$1.env" --state "$W/$1" programs > "$W/$1.out" 2>&1
  echo $?
}

rc=$(run newest "http://127.0.0.1:$PORT" "")
g=$(sed -n 's/^G2_START=//p' "$W/newest/ids.env")
if [ "$g" = 24363 ]; then ok "newest final: G2_START=24363 recorded (rc $rc at the stubbed token deploy)"; else bad "newest final: G2_START '$g'"; sed 's/^/  /' "$W/newest.out" | tail -8; fi
if grep -q '^host last' "$STUB_LOG"; then bad "newest final: HOST last was called"; else ok "newest final: HOST last not called"; fi
if head -1 "$STUB_LOG" | grep -q '^cli deploy --which token'; then ok "newest final: the token deploy came after the start step"; else bad "newest final: first stub call '$(head -1 "$STUB_LOG")'"; fi
grep -q 'the newest LEZ block whose L1 post is final' "$W/newest.out" && ok "newest final: says why" || bad "newest final: no explanation line"

rc=$(run unreachable "http://127.0.0.1:1" "")
if [ "$rc" != 0 ] && ! grep -q '^G2_START=' "$W/unreachable/ids.env" && [ ! -s "$STUB_LOG" ]; then
  ok "node unreachable: dies before any deploy, no G2_START ($(grep -o 'FAILED: G2_START[^:]*' "$W/unreachable.out"))"
else
  bad "node unreachable: rc $rc, ids $(tr '\n' ' ' < "$W/unreachable/ids.env"), calls $(tr '\n' ';' < "$STUB_LOG")"
fi

rc=$(run given "http://127.0.0.1:$PORT" "0x$(printf 'ab%.0s' $(seq 32))")
g=$(sed -n 's/^G2_START=//p' "$W/given/ids.env")
if [ "$g" = 99999 ] && grep -q '^host last' "$STUB_LOG"; then ok "CHECKPOINT_MSG given: G2_START from HOST last (99999), as before"; else bad "CHECKPOINT_MSG given: G2_START '$g'"; fi

[ "$fails" = 0 ] && echo "ALL PASSED" || echo "$fails FAILED"
exit $((fails > 0))
