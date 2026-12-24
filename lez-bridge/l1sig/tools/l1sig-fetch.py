# SPDX-License-Identifier: MIT OR Apache-2.0
"""l1sig-fetch: the accredited-checkpoint route's witness maker (branch seqsig-accredited). Stdlib only;
run with `python3 -I`.

READ-ONLY: it only sends HTTP GETs to a Logos Blockchain node (`/cryptarchia/blocks?slot_from&slot_to`,
`/cryptarchia/blocks/<id>`, `/cryptarchia/info`, `/cryptarchia/headers`, `/channel/<id>`), at most
`--rate` a second (default 2). With `--fixture DIR` it sends nothing and reads the same answers from
files (the tests' mode): `blocks-slot_from=A&slot_to=B.json`, `block-<id>.json`, `info.json`,
`headers.json`, `channel.json`.

  collect  --node URL | --fixture DIR  --channel HEX  [--slots A:B ...] [--block-ids ID,...] [--recent N]
           [--era HEX] --out POSTS.json
      every inscription (and channel config op) of the channel in those L1 blocks, as canonical
      transaction bytes in the era's format (no --era: node 0.3.4's), checked here (transaction hash =
      the node's, signature valid), with the channel's L1 state (accredited keys in L1 order,
      thresholds, config tip). Same layout as testdata/testnet-0101-posts.json.
  scan     --node URL | --fixture DIR  --channel HEX --from SLOT --to SLOT [--step 5000] [--era HEX]
           --out SCAN.jsonl
      walks slot ranges oldest first and appends one JSON line per range: the channel's posts (compact:
      no transaction bytes unless --keep-tx) and config ops (in full), the L1 block count, uncle headers
      seen, and every ChannelConfig op of ANY channel raw; resumable (ranges already in the file are skipped). For long windows.
  witness  --posts POSTS.json --kind checkpoint|update --anchor LEZ_ID --sign LEZ_ID,...
           [--hypothetical-threshold T] [--config-tip HEX] --out W.json
      the run of posts from the one carrying LEZ block ANCHOR to the last one in --sign, signatures
      kept only on --sign. The committee is the posts file's channel state; --hypothetical-threshold
      replaces its threshold and marks the witness HYPOTHETICAL.
  synth    --blocks-dir D --from N --to M [--anchor A] --seeds S,... --sign-at K,... --threshold T [--era HEX]
           [--kind update|checkpoint] [--channel HEX] --out W.json
      SYNTHETIC: LEZ blocks N..M (borsh, `block-<id>.bin` as outbound_host caches them) wrapped in
      made-up inscriptions signed by throwaway keys from the one-byte seeds (seed k for block N+k);
      signatures kept at positions --sign-at. For executor measurements only.
  synth-committee --seeds S,... --threshold T [--config-tip HEX] --out CHANNEL.json
      SYNTHETIC, TEST ONLY: the node's GET /channel answer for throwaway keys from the one-byte seeds (a
      rehearsal's fake node serves it). With synth's --committee-seeds (same order), --parent (the gate's
      checkpoint MsgId) and --posts-out, a rehearsal chains updates through an L1SigGate.
  synth-size --bytes B --posts P --threshold T [--era HEX] --out W.json
      SYNTHETIC: P made-up LEZ blocks of about B bytes each (Blake2b cost per byte), every post signed by
      its own throwaway key; a checkpoint witness.
  synth-aux --what equivocation|rotation|post [--era HEX] --out W.json
      SYNTHETIC aux witnesses (one double post; a 4-key, threshold-3 committee rotating to 3 keys; one signed post).

The witness JSON is what `l1sig-witness` (lez-bridge/l1sig, feature cli) turns into a guest's input.
"""
import argparse
import json
import os
import struct
import sys
import time
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import l1sig_ref as R  # noqa: E402


class Source:
    """GETs from a node, or the same answers from fixture files."""

    def __init__(self, node=None, fixture=None, rate=2.0):
        if (node is None) == (fixture is None):
            raise SystemExit("give exactly one of --node and --fixture")
        if node is not None and not node.startswith(("http://", "https://")):
            raise SystemExit("--node must be an http(s) URL")
        self.node = node.rstrip("/") if node else None
        self.fixture = fixture
        self.gap = 1.0 / max(rate, 0.1)
        self.last = 0.0
        self.gets = []

    def get(self, path, fixture_name):
        self.gets.append(path)
        if self.fixture is not None:
            with open(os.path.join(self.fixture, fixture_name)) as f:
                return json.load(f)
        wait = self.last + self.gap - time.time()
        if wait > 0:
            time.sleep(wait)
        self.last = time.time()
        req = urllib.request.Request(self.node + path, method="GET", headers={"Accept": "application/json"})
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.load(r)

    def blocks_by_slot(self, a, b):
        q = f"slot_from={a}&slot_to={b}"
        return self.get(f"/cryptarchia/blocks?{q}", f"blocks-{q}.json")

    def block(self, block_id):
        return self.get(f"/cryptarchia/blocks/{block_id}", f"block-{block_id}.json")

    def recent_ids(self, n):
        info = self.get("/cryptarchia/info", "info.json")["cryptarchia_info"]
        q = urllib.parse.urlencode({"from": info["tip"], "to": info["lib"]})
        return self.get(f"/cryptarchia/headers?{q}", "headers.json")[:n]

    def channel(self, ch):
        return self.get(f"/channel/{ch}", "channel.json")


def _proof_sig(p):
    return bytes.fromhex(p["Ed25519Sig"]) if isinstance(p, dict) and "Ed25519Sig" in p else None


def _multisig(p):
    """[(index, sig)] of a ChannelMultiSigProof as JSON (an object keyed by index, or a list of pairs).
    GUESS: no config op was ever recorded; the shape follows the node's serde of a BTreeMap."""
    if not isinstance(p, dict):
        return None
    body = p.get("ChannelMultiSigProof") or p.get("ChannelMultiSig")
    if body is None:
        return None
    sigs = body.get("signatures", body)
    items = sigs.items() if isinstance(sigs, dict) else sigs
    out = []
    for item in items:
        if isinstance(item, dict):
            i, s = item.get("channel_key_index", item.get("index")), item.get("signature")
        else:
            i, s = item
        out.append((int(i), bytes.fromhex(s)))
    return sorted(out)


def extract(blocks, channel, digest, finalized, anomalies=None):
    """Posts and config ops of `channel` in node block JSON; each re-encoded, hashed and checked. With an
    `anomalies` list, a transaction that fails a check is recorded there and skipped instead of stopping."""
    posts, configs = [], []

    def bad(msg):
        if anomalies is None:
            raise SystemExit(msg)
        anomalies.append(msg)
    for b in blocks:
        hdr = b["header"]
        for t in b["transactions"]:
            mt = t["mantle_tx"]
            ops = mt["ops"]
            for k, op in enumerate(ops):
                pl = op["payload"]
                code = op["opcode"]
                if code == R.OP_INSCRIBE and pl["channel_id"] == channel:
                    if k != 0:
                        bad(f"L1 block {hdr['id']}: the inscription is op {k}, not the first")
                        continue
                    enc = R.encode_tx(mt, digest)
                    th, ins = R.parse_post(enc, digest)
                    if th.hex() != mt["hash"]:
                        bad(f"L1 block {hdr['id']}: transaction hash differs from the node's (wrong --era?)")
                        continue
                    sig = _proof_sig(t["ops_proofs"][0])
                    if sig is None or not R.ed25519_verify(ins["signer"], th, sig):
                        bad(f"L1 block {hdr['id']}: inscription signature does not verify")
                        continue
                    lez = R.lez_block(ins["payload"])
                    posts.append({
                        "lez_block_id": lez[0] if lez else None,
                        "lez_prev_hash": lez[1].hex() if lez else None,
                        "lez_block_hash": lez[2].hex() if lez else None,
                        "lez_hash_ok": bool(lez and lez[3]),
                        "lez_block_len": len(ins["payload"]),
                        "l1_block_id": hdr["id"], "l1_slot": hdr["slot"], "l1_final_when_read": finalized,
                        "tx": enc.hex(), "tx_hash": th.hex(), "signature": sig.hex(),
                        "signer": ins["signer"].hex(), "parent": ins["parent"].hex(), "msg_id": ins["msg_id"].hex(),
                    })
                elif code == R.OP_CONFIG and pl.get("channel") == channel:
                    if k != 0:
                        bad(f"L1 block {hdr['id']}: the config op is op {k}, not the first")
                        continue
                    enc = R.encode_tx(mt, digest)
                    th, cfg = R.parse_config(enc, digest)
                    if th.hex() != mt["hash"]:
                        bad(f"L1 block {hdr['id']}: config transaction hash differs from the node's")
                        continue
                    configs.append({
                        "l1_block_id": hdr["id"], "l1_slot": hdr["slot"], "l1_final_when_read": finalized,
                        "tx": enc.hex(), "tx_hash": th.hex(), "parent": cfg["parent"].hex(), "id": cfg["id"].hex(),
                        "keys": [x.hex() for x in cfg["keys"]], "configuration_threshold": cfg["configuration_threshold"],
                        "sigs": [{"index": i, "sig": s.hex()} for i, s in (_multisig(t["ops_proofs"][0]) or [])],
                    })
    return posts, configs


def cmd_collect(a):
    src = Source(a.node, a.fixture, a.rate)
    digest = bytes.fromhex(a.era) if a.era else None
    posts, configs = [], []
    for rng in a.slots or []:
        lo, hi = (int(x) for x in rng.split(":"))
        p, c = extract(src.blocks_by_slot(lo, hi), a.channel, digest, True)
        posts += p
        configs += c
    ids = [x for x in (a.block_ids or "").split(",") if x]
    if a.recent:
        ids += src.recent_ids(a.recent)
    unreachable, anomalies = [], []
    if ids:
        got = []
        for i in ids:
            try:
                got.append(src.block(i))
            except Exception as e:  # an orphaned (uncle) block the node does not serve: record what it answered
                unreachable.append({"id": i, "error": str(e)[:200]})
        p, c = extract(got, a.channel, digest, False, anomalies if a.tolerant else None)
        posts += p
        configs += c
    seen = set()
    posts = [p for p in sorted(posts, key=lambda p: (p["lez_block_id"] or -1, p["msg_id"]))
             if not (p["msg_id"] in seen or seen.add(p["msg_id"]))]
    st = src.channel(a.channel)
    keys = st["accredited_keys"]
    for p in posts:
        p["signer_index"] = keys.index(p["signer"]) if p["signer"] in keys else None
    doc = {
        "what": "channel posts collected read-only by l1sig-fetch.py" + (" (fixture mode)" if a.fixture else ""),
        "channel": a.channel,
        "era": a.era,
        "committee": {
            "keys": keys,
            "configuration_threshold": st["configuration_threshold"],
            "transfer_threshold": st.get("transfer_threshold"),
            "posting_timeframe": st.get("posting_timeframe"),
            "posting_timeout": st.get("posting_timeout"),
            "config_tip": st.get("config_tip_hash"),
        },
        "posts": posts,
        "configs": configs,
        "unreachable": unreachable,
        "anomalies": anomalies,
        "gets": src.gets,
    }
    _write(a.out, doc)
    print(f"{len(posts)} posts, {len(configs)} config ops; {len(src.gets)} GETs")


def cmd_scan(a):
    src = Source(a.node, a.fixture, a.rate)
    digest = bytes.fromhex(a.era) if a.era else None
    done = set()
    if os.path.exists(a.out):
        with open(a.out) as f:
            for line in f:
                if line.strip():
                    done.add(json.loads(line)["from"])
    lo = a.from_
    with open(a.out, "a") as out:
        while lo <= a.to:
            hi = min(lo + a.step - 1, a.to)
            if lo in done:
                lo = hi + 1
                continue
            blocks = src.blocks_by_slot(lo, hi)
            anomalies = []
            posts, configs = extract(blocks, a.channel, digest, True, anomalies)
            if not a.keep_tx:
                for p in posts:
                    p["tx_len"] = len(p.pop("tx")) // 2
            uncles = [u.get("id") if isinstance(u, dict) else u for b in blocks for u in (b.get("uncle_headers") or [])]
            # every ChannelConfig op of ANY channel, raw (its JSON field names are not known yet)
            config_ops_any = [{"l1_block_id": b["header"]["id"], "op": op, "proofs": t.get("ops_proofs")}
                              for b in blocks for t in b["transactions"] for op in t["mantle_tx"]["ops"]
                              if op.get("opcode") == R.OP_CONFIG]
            out.write(json.dumps({"from": lo, "to": hi, "l1_blocks": len(blocks), "posts": posts, "configs": configs,
                                  "uncles": uncles, "config_ops_any": config_ops_any,
                                  "anomalies": anomalies}) + "\n")
            out.flush()
            print(f"{lo}..{hi}: {len(blocks)} L1 blocks, {len(posts)} posts, {len(configs)} config ops of the channel, "
                  f"{len(config_ops_any)} of any channel, {len(uncles)} uncles", flush=True)
            lo = hi + 1


def _committee(doc, threshold=None, config_tip=None):
    c = doc["committee"]
    return {
        "channel": doc["channel"],
        "config_id": config_tip or c.get("config_tip") or "00" * 32,
        "threshold": int(threshold if threshold is not None else c["configuration_threshold"]),
        "keys": c["keys"],
    }


def cmd_witness(a):
    with open(a.posts) as f:
        doc = json.load(f)
    by_lez = {p["lez_block_id"]: p for p in doc["posts"] if p["lez_block_id"] is not None}
    sign = [int(x) for x in a.sign.split(",")]
    if a.anchor not in by_lez:
        raise SystemExit(f"no post carries LEZ block {a.anchor}")
    first = a.from_ if a.from_ is not None else a.anchor
    if first not in by_lez or first > a.anchor:
        raise SystemExit(f"--from {first}: no such post at or before the anchor")
    run = [by_lez[first]]
    by_parent = {p["parent"]: p for p in doc["posts"]}
    while run[-1]["lez_block_id"] != max(sign):
        nxt = by_parent.get(run[-1]["msg_id"])
        if nxt is None:
            raise SystemExit(f"the MsgId chain breaks after LEZ block {run[-1]['lez_block_id']}")
        run.append(nxt)
    w = {
        "kind": a.kind,
        "era": doc.get("era"),
        "committee": _committee(doc, a.hypothetical_threshold, a.config_tip),
        "anchor": {"block_id": a.anchor, "block_hash": by_lez[a.anchor]["lez_block_hash"]},
        "start": {"parent": run[0]["parent"], "tip": {"block_id": run[0]["lez_block_id"] - 1, "block_hash": run[0]["lez_prev_hash"]}},
        "next_era": None,
        "posts": [{"tx": p["tx"], "sig": p["signature"] if p["lez_block_id"] in sign else None} for p in run],
    }
    if a.hypothetical_threshold is not None:
        w["note"] = (f"HYPOTHETICAL: threshold {a.hypothetical_threshold} replaces the channel's "
                     f"{doc['committee']['configuration_threshold']}")
    _write(a.out, w)
    print(f"{len(run)} posts, {len(sign)} signed")


def _post(digest, channel, payload, parent, seed):
    op = channel + struct.pack("<I", len(payload)) + payload + parent + R.ed25519_public(seed)
    tx = (digest or b"") + bytes([2, R.OP_INSCRIBE]) + op + bytes([R.OP_TRANSFER]) + R.enc_transfer(
        {"inputs": ["01" + "00" * 31], "outputs": [{"value": 2, "pk": "03" + "00" * 31}]})
    return tx, R.ed25519_sign(seed, R.tx_hash(tx)), R.b2b(op)


def _block(bid, prev, body):
    b = struct.pack("<Q", bid) + prev + b"\x00" * 32 + struct.pack("<Q", 1_800_000_000_000 + bid) + body + b"\x00"
    h = R.sha256(R.LEZ_BLOCK_PREFIX + b[:40] + b[72:-1])
    return b[:40] + h + b[72:], h


def _synth_witness(kind, digest, channel, blocks, seeds, sign_at, threshold, anchor_hash, first_id, start_prev,
                   committee_seeds=None, start_parent=b"\x77" * 32, config_tip="cf" * 32):
    keys, posts, parent = [], [], start_parent
    for s in committee_seeds or seeds:
        k = R.ed25519_public(bytes([s]) * 32).hex()
        if k not in keys:
            keys.append(k)
    for i, (b, s) in enumerate(zip(blocks, seeds)):
        tx, sig, mid = _post(digest, channel, b, parent, bytes([s]) * 32)
        posts.append({"tx": tx.hex(), "sig": sig.hex() if i in sign_at else None})
        parent = mid
    return {
        "kind": kind,
        "era": digest.hex() if digest else None,
        "committee": {"channel": channel.hex(), "config_id": config_tip, "threshold": threshold, "keys": keys},
        "anchor": {"block_id": first_id, "block_hash": anchor_hash.hex()},
        "start": {"parent": start_parent.hex(), "tip": {"block_id": first_id - 1, "block_hash": start_prev.hex()}},
        "next_era": None,
        "posts": posts,
        "note": "SYNTHETIC: throwaway keys from one-byte seeds; no such posts exist on any chain",
    }


def cmd_synth(a):
    digest = bytes.fromhex(a.era) if a.era else None
    blocks = []
    for i in range(a.from_, a.to + 1):
        with open(os.path.join(a.blocks_dir, f"block-{i}.bin"), "rb") as f:
            blocks.append(f.read())
    h0 = R.lez_block(blocks[0])
    if not h0 or not h0[3] or h0[0] != a.from_:
        raise SystemExit(f"block-{a.from_}.bin is not LEZ block {a.from_} with a hash that recomputes")
    seeds = [int(x) for x in a.seeds.split(",")]
    if len(seeds) == 1:
        seeds = seeds * len(blocks)
    if len(seeds) != len(blocks):
        raise SystemExit("one seed per block (or one for all)")
    anchor = a.anchor if a.anchor is not None else a.from_
    if not a.from_ <= anchor <= a.to:
        raise SystemExit("--anchor must be within --from..--to")
    ha = R.lez_block(blocks[anchor - a.from_])
    cseeds = [int(x) for x in a.committee_seeds.split(",")] if a.committee_seeds else None
    w = _synth_witness(a.kind, digest, bytes.fromhex(a.channel), blocks, seeds,
                       {int(x) for x in a.sign_at.split(",")}, a.threshold, h0[2], a.from_, h0[1],
                       cseeds, bytes.fromhex(_bare(a.parent)), _bare(a.config_tip))
    w["anchor"] = {"block_id": anchor, "block_hash": ha[2].hex()}
    _write(a.out, w)
    if a.posts_out:
        # each post's LEZ block and MsgId, to find the checkpoint a run moves the gate to
        parent, rows = bytes.fromhex(_bare(a.parent)), []
        for i, (b, sd) in enumerate(zip(blocks, seeds)):
            _, _, mid = _post(digest, bytes.fromhex(a.channel), b, parent, bytes([sd]) * 32)
            rows.append({"lez_block_id": a.from_ + i, "msg_id": mid.hex(), "parent": parent.hex(), "seed": sd})
            parent = mid
        _write(a.posts_out, {"note": "SYNTHETIC: TEST ONLY", "posts": rows})
    print(f"{len(blocks)} posts of LEZ {a.from_}..{a.to}, {sum(len(b) for b in blocks)} block bytes")


def _bare(h):
    h = h.lower()
    return h[2:] if h.startswith("0x") else h


def cmd_synth_committee(a):
    """SYNTHETIC, TEST ONLY: a channel answer (the node's GET /channel/<id> format) for throwaway keys made
    from one-byte seeds, in the given order. The keys' secrets are the seeds themselves: nothing secret is
    written, and nothing here is a real committee."""
    seeds = [int(x) for x in a.seeds.split(",")]
    keys = [R.ed25519_public(bytes([s]) * 32).hex() for s in seeds]
    if len(set(keys)) != len(keys):
        raise SystemExit("seeds repeat")
    if not 0 < a.threshold <= len(keys) or 2 * a.threshold <= len(keys):
        raise SystemExit(f"threshold {a.threshold} is not a majority of {len(keys)} keys")
    _write(a.out, {
        "accredited_keys": keys, "configuration_threshold": a.threshold, "config_tip_hash": _bare(a.config_tip),
        "transfer_threshold": a.threshold,
        "note": "SYNTHETIC, TEST ONLY: throwaway keys from one-byte seeds; no such committee exists on any chain",
    })
    print(f"{len(keys)} throwaway keys, threshold {a.threshold}")


def cmd_synth_size(a):
    digest = bytes.fromhex(a.era) if a.era else None
    blocks, prev = [], b"\x5a" * 32
    for i in range(a.posts):
        b, h = _block(1000 + i, prev, bytes([i % 251]) * max(0, a.bytes - 81))
        if i == 0:
            first = h
        blocks.append(b)
        prev = h
    w = _synth_witness("checkpoint", digest, b"\xc4" * 32, blocks, list(range(1, a.posts + 1)),
                       set(range(a.posts)), a.threshold, first, 1000, b"\x5a" * 32)
    _write(a.out, w)
    print(f"{a.posts} posts of {a.bytes} bytes")


def cmd_synth_aux(a):
    digest = bytes.fromhex(a.era) if a.era else None
    era = digest.hex() if digest else None
    ch = b"\xc4" * 32
    if a.what == "post":
        b1, _ = _block(70, b"\x01" * 32, b"one")
        t1, s1, _ = _post(digest, ch, b1, b"\x42" * 32, b"\x03" * 32)
        w = {"kind": "post", "post": {"era": era, "tx": t1.hex(), "sig": s1.hex()}}
    elif a.what == "equivocation":
        b1, _ = _block(70, b"\x01" * 32, b"one")
        b2, _ = _block(70, b"\x01" * 32, b"two")
        p = b"\x42" * 32
        t1, s1, _ = _post(digest, ch, b1, p, b"\x03" * 32)
        t2, s2, _ = _post(digest, ch, b2, p, b"\x03" * 32)
        w = {"kind": "equivocation", "a": {"era": era, "tx": t1.hex(), "sig": s1.hex()},
             "b": {"era": era, "tx": t2.hex(), "sig": s2.hex()}}
    else:
        old = [R.ed25519_public(bytes([s]) * 32) for s in (1, 2, 3, 4)]
        new = [R.ed25519_public(bytes([s]) * 32) for s in (2, 5, 6)]
        op = ch + b"\xcf" * 32 + struct.pack("<H", 3) + b"".join(new) + struct.pack("<IIHH", 900, 150, 2, 2)
        tx = (digest or b"") + bytes([1, R.OP_CONFIG]) + op
        th = R.tx_hash(tx)
        w = {"kind": "rotation", "era": era,
             "committee": {"channel": ch.hex(), "config_id": "cf" * 32, "threshold": 3, "keys": [k.hex() for k in old]},
             "config": {"tx": tx.hex(), "sigs": [{"index": i, "sig": R.ed25519_sign(bytes([s]) * 32, th).hex()}
                                                 for i, s in ((0, 1), (1, 2), (3, 4))]}}
    w["note"] = "SYNTHETIC: throwaway keys from one-byte seeds"
    _write(a.out, w)


def _write(path, doc):
    with open(path, "w") as f:
        json.dump(doc, f, indent=1)
        f.write("\n")


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("collect")
    c.add_argument("--node")
    c.add_argument("--fixture")
    c.add_argument("--rate", type=float, default=2.0)
    c.add_argument("--channel", required=True)
    c.add_argument("--slots", action="append")
    c.add_argument("--block-ids")
    c.add_argument("--recent", type=int)
    c.add_argument("--era")
    c.add_argument("--tolerant", action="store_true", help="record transactions that fail a check instead of stopping")
    c.add_argument("--out", required=True)
    sc = sub.add_parser("scan")
    sc.add_argument("--node")
    sc.add_argument("--fixture")
    sc.add_argument("--rate", type=float, default=1.0)
    sc.add_argument("--channel", required=True)
    sc.add_argument("--from", dest="from_", type=int, required=True)
    sc.add_argument("--to", type=int, required=True)
    sc.add_argument("--step", type=int, default=5000)
    sc.add_argument("--era")
    sc.add_argument("--keep-tx", action="store_true")
    sc.add_argument("--out", required=True)
    w = sub.add_parser("witness")
    w.add_argument("--posts", required=True)
    w.add_argument("--kind", choices=["checkpoint", "update"], required=True)
    w.add_argument("--anchor", type=int, required=True)
    w.add_argument("--sign", required=True)
    w.add_argument("--from", dest="from_", type=int, help="first post of the run (the gate's checkpoint + 1); default: the anchor")
    w.add_argument("--hypothetical-threshold", type=int)
    w.add_argument("--config-tip")
    w.add_argument("--out", required=True)
    s = sub.add_parser("synth")
    s.add_argument("--blocks-dir", required=True)
    s.add_argument("--from", dest="from_", type=int, required=True)
    s.add_argument("--to", type=int, required=True)
    s.add_argument("--seeds", required=True)
    s.add_argument("--anchor", type=int, help="the LEZ block the update ends at (default --from); posts before it are the unsigned prefix")
    s.add_argument("--sign-at", required=True)
    s.add_argument("--threshold", type=int, required=True)
    s.add_argument("--era")
    s.add_argument("--kind", choices=["checkpoint", "update"], default="update")
    s.add_argument("--channel", default="c4" * 32)
    s.add_argument("--committee-seeds", help="the committee's keys, in order (default: the post seeds' keys in order of first use)")
    s.add_argument("--parent", default="77" * 32, help="the first post's parent MsgId (a gate's checkpointMsg)")
    s.add_argument("--config-tip", default="cf" * 32)
    s.add_argument("--posts-out", help="also write each post's LEZ block id and MsgId here")
    s.add_argument("--out", required=True)
    sk = sub.add_parser("synth-committee")
    sk.add_argument("--seeds", required=True)
    sk.add_argument("--threshold", type=int, required=True)
    sk.add_argument("--config-tip", default="cf" * 32)
    sk.add_argument("--out", required=True)
    z = sub.add_parser("synth-size")
    z.add_argument("--bytes", type=int, required=True)
    z.add_argument("--posts", type=int, required=True)
    z.add_argument("--threshold", type=int, required=True)
    z.add_argument("--era")
    z.add_argument("--out", required=True)
    x = sub.add_parser("synth-aux")
    x.add_argument("--what", choices=["equivocation", "rotation", "post"], required=True)
    x.add_argument("--era")
    x.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    {"collect": cmd_collect, "scan": cmd_scan, "witness": cmd_witness, "synth": cmd_synth, "synth-size": cmd_synth_size,
     "synth-aux": cmd_synth_aux, "synth-committee": cmd_synth_committee}[a.cmd](a)


if __name__ == "__main__":
    main()
