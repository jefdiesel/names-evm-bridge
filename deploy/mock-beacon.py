# SPDX-License-Identifier: MIT OR Apache-2.0
"""mock-beacon.py FIXTURES PORT: a loopback Beacon API that serves ONLY the recorded Sepolia light-client fixtures
(lez-bridge/attest/fixtures/sepolia/: genesis, fork schedule, the two bootstraps, the finality update, the period
updates), for `lez-bridge attest init|update` on throwaway chains. The same server scripts/e2e-ci.sh runs inline
(step 6); deploy/test-deploy-attest.sh runs this copy. Binds 127.0.0.1 only; stdlib; python3 -I."""
import http.server, json, os, struct, sys, urllib.parse

fx, port = sys.argv[1], int(sys.argv[2])
meta = json.load(open(os.path.join(fx, "meta.json")))
fork_sched = open(os.path.join(fx, "fork_schedule.json"), "rb").read()
boots = {}
for name in ("bootstrap_same_period", "bootstrap_prev_period"):
    entry = meta[name]
    root = entry["block_root"].lower()
    boots[root] = (entry["slot"], open(os.path.join(fx, name + ".ssz"), "rb").read())
updates = {}
for u in meta["updates"]:
    p = int(u["period"])
    digest = bytes.fromhex(u["fork_digest"])
    payload = open(os.path.join(fx, f"update_period_{p}.ssz"), "rb").read()
    updates[p] = struct.pack("<Q", 4 + len(payload)) + digest + payload
fin_ssz = open(os.path.join(fx, "finality_update.ssz"), "rb").read()

class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *a):
        sys.stdout.write("%s - %s\n" % (self.address_string(), fmt % a)); sys.stdout.flush()
    def send_raw(self, code, ctype, body, extra=None):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        p = u.path
        if p == "/eth/v1/beacon/genesis":
            body = json.dumps({"data": {
                "genesis_validators_root": meta["genesis_validators_root"],
                "genesis_time": str(meta["genesis_time"]),
            }}).encode()
            return self.send_raw(200, "application/json", body)
        if p == "/eth/v1/config/fork_schedule":
            return self.send_raw(200, "application/json", fork_sched)
        if p.startswith("/eth/v1/beacon/headers/"):
            root = p.rsplit("/", 1)[-1].lower()
            if root in boots:
                slot = boots[root][0]
                body = json.dumps({"data": {"root": root, "header": {"message": {"slot": str(slot)}}}}).encode()
                return self.send_raw(200, "application/json", body)
            return self.send_raw(404, "application/json", b'{"message":"unknown header"}')
        if p.startswith("/eth/v1/beacon/light_client/bootstrap/"):
            root = p.rsplit("/", 1)[-1].lower()
            if root in boots:
                return self.send_raw(200, "application/octet-stream", boots[root][1], {"eth-consensus-version": "gloas"})
            return self.send_raw(404, "application/json", b'{"message":"unknown bootstrap"}')
        if p == "/eth/v1/beacon/light_client/finality_update":
            return self.send_raw(200, "application/octet-stream", fin_ssz, {"eth-consensus-version": "gloas"})
        if p == "/eth/v1/beacon/light_client/updates":
            qs = urllib.parse.parse_qs(u.query)
            sp = int(qs.get("start_period", ["-1"])[0])
            if sp in updates:
                return self.send_raw(200, "application/octet-stream", updates[sp], {"eth-consensus-version": "gloas"})
            return self.send_raw(404, "application/json", b'{"message":"unknown period"}')
        return self.send_raw(404, "application/json", b'{"message":"not found"}')

http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
