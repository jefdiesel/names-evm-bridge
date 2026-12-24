#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""RFP-021 R10: update latency from a follower's log, read only.

  python3 -I tools/latency.py <log> [<log> ...]

Takes lc-follower's JSON lines (`"event": "applied"` with `store_slot`, branch lc-daemon) or the
shell loops' loop.log lines (`... slot A -> B ...`, public-demo/prove/lc-public-loop.sh and
lc-handoff.sh). For each send: how old the new head was when it landed (send time minus the
start of its beacon slot, Sepolia genesis 1655733600, 12 s slots) and how old the store's head was
just before. Prints one summary line per log.
"""
import datetime, json, re, statistics, sys

GENESIS, SPS = 1655733600, 12


def t(s):
    return datetime.datetime.strptime(s, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=datetime.timezone.utc).timestamp()


def sends(path):
    out = []
    for line in open(path, encoding="utf-8"):
        line = line.strip()
        if line.startswith("{"):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if e.get("event") == "applied" and e.get("step") == "finality" and "store_slot" in e:
                out.append((t(e["ts"]), e["store_slot_before"], e["store_slot"]))
            continue
        m = re.match(r"^(\S+) (?:finality|sent) .*? slot (\d+) -> (\d+)", line)
        if m:
            out.append((t(m.group(1)), int(m.group(2)), int(m.group(3))))
    return out


for p in sys.argv[1:]:
    s = sends(p)
    if not s:
        print("%s: no finality sends" % p)
        continue
    head = [(ts - (GENESIS + b * SPS)) / 60 for ts, a, b in s]
    before = [(ts - (GENESIS + a * SPS)) / 60 for ts, a, b in s]
    gaps = [(y[0] - x[0]) / 60 for x, y in zip(s, s[1:])]
    print("%s: %d finality sends; new head age at send min/median/max %.1f/%.1f/%.1f min; store head age just before median/max %.1f/%.1f min; gap between sends median %s min"
          % (p, len(s), min(head), statistics.median(head), max(head), statistics.median(before), max(before),
             "%.1f" % statistics.median(gaps) if gaps else "-"))
