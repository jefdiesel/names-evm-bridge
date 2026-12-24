#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""lez-loopback-forward.py: a loopback JSON-RPC forwarder to ONE LEZ sequencer endpoint.

    python3 -I deploy/lez-loopback-forward.py --upstream https://<published testnet RPC URL> [--listen 127.0.0.1:3601]

Why: `lez-bridge` talks only to loopback sequencers and the one named demo chain (`allowed_sequencer`
in lez-bridge/cli/src/main.rs: a typo or look-alike host never gets a transaction or a claim's secret),
and `outbound_host --rpc` speaks plain HTTP only. Both then use http://127.0.0.1:3601 and this process
holds the single upstream URL, given once, on purpose. It forwards POST bodies (JSON, at most 4 MiB) to
the upstream with its own Host and TLS, and returns the upstream's status and body. No logging of
bodies (a claim carries its secret only inside the proof, but log nothing anyway). Stdlib only.
"""
import argparse
import http.server
import json
import sys
import urllib.error
import urllib.parse
import urllib.request

MAX_BODY = 4 * 1024 * 1024


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--upstream", required=True, help="the sequencer's JSON-RPC URL (https; http only for a loopback host)")
    ap.add_argument("--listen", default="127.0.0.1:3601")
    ap.add_argument("--timeout", type=float, default=120.0)
    ap.add_argument("--check", action="store_true", help="only check the arguments, then exit (deploy/lc-launchd.sh)")
    a = ap.parse_args()
    up = urllib.parse.urlsplit(a.upstream)
    loop = up.hostname in ("127.0.0.1", "localhost", "::1")
    if up.scheme != "https" and not (up.scheme == "http" and loop):
        sys.exit("--upstream must be https (http only for a loopback host)")
    if up.username or up.password or up.query or up.fragment:
        sys.exit("--upstream: no credentials, query or fragment")
    host, port = a.listen.rsplit(":", 1)
    if host not in ("127.0.0.1", "localhost", "::1"):
        sys.exit("--listen must be a loopback address")
    if a.check:
        return

    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            sys.stderr.write("%s %s\n" % (self.command, args[1] if len(args) > 1 else ""))

        def reply(self, code, body, ctype="application/json"):
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            self.reply(405, b'{"error":"POST only"}')

        def do_POST(self):
            n = int(self.headers.get("Content-Length") or 0)
            if n <= 0 or n > MAX_BODY:
                return self.reply(413, b'{"error":"body size"}')
            body = self.rfile.read(n)
            try:
                json.loads(body)
            except ValueError:
                return self.reply(400, b'{"error":"not JSON"}')
            req = urllib.request.Request(a.upstream, data=body, method="POST",
                                         headers={"Content-Type": "application/json", "User-Agent": "lez-loopback-forward/1"})
            try:
                with urllib.request.urlopen(req, timeout=a.timeout) as r:
                    self.reply(r.status, r.read(), r.headers.get("Content-Type", "application/json"))
            except urllib.error.HTTPError as e:
                self.reply(e.code, e.read() or b"{}")
            except (urllib.error.URLError, TimeoutError, OSError) as e:
                self.reply(502, json.dumps({"error": "upstream: %s" % type(e).__name__}).encode())

    srv = http.server.ThreadingHTTPServer((host, int(port)), H)
    sys.stderr.write("forwarding http://%s:%s/ -> %s\n" % (host, port, a.upstream))
    srv.serve_forever()


if __name__ == "__main__":
    main()
