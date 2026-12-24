#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""The LEZ protocol table (networks/lez-protocols.json), its golden vectors and every hand-written copy.

Offline, stdlib only, from the repository root:
    PYTHONDONTWRITEBYTECODE=1 python3 -I networks/test_lez_protocols.py

- The table is well formed and every network profile in networks/ names a protocol it lists.
- The golden vectors (networks/vectors/lez-<protocol>.json, written from LEZ's own crates by
  lez-bridge/cli/src/network.rs `lez_vectors`) recompute from the table: PDAs, public account ids,
  the keyed message a signer signs (zone included) and the genesis zone.
- Every copy of a table value elsewhere (Python services, generators, the module's Rust, the deposit
  page's JS, the outbound guest's block-hash prefix) equals the table. The module and the page cannot
  read this file at build time (the module build sees only modules/lez_bridge/, the page must stay
  self-contained), so their copies are pinned here instead.
"""
import glob, hashlib, importlib.util, json, os, re, sys, unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
NET = os.path.join(ROOT, "networks")
TABLE = json.load(open(os.path.join(NET, "lez-protocols.json")))["protocols"]
KEYS = ["tag", "commit", "pda_prefix", "public_account_id", "public_prefix", "initial_key_prefix", "key_commitment_prefix",
        "message_prefix_public", "message_prefix_privacy", "keyed_prefix_public", "keyed_prefix_privacy", "signature_zone",
        "genesis_zone_domain", "zone_rpc", "genesis_salt", "block_hash_prefix", "stake_program", "stake_config_seed",
        "system_upgrader_name_prefix", "privacy_circuit_id"]


def p32(text):
    b = text.encode()
    assert len(b) <= 32, text
    return b + b"\0" * (32 - len(b))


def sha(*parts):
    return hashlib.sha256(b"".join(parts)).digest()


def public_account_raw(proto, pk):
    p = TABLE[proto]
    if p["public_account_id"] == "pk":
        return sha(p32(p["public_prefix"]), pk)
    c = sha(p32(p["key_commitment_prefix"]), pk)
    return sha(p32(p["public_prefix"]), sha(p32(p["initial_key_prefix"]), c))


def keyed_message(proto, zone, message_borsh, next_keys_borsh):
    p = TABLE[proto]
    mh = sha(p32(p["message_prefix_public"]), message_borsh)
    if p["signature_zone"] == "none":
        return sha(p32(p["keyed_prefix_public"]), mh, next_keys_borsh)
    return sha(p32(p["keyed_prefix_public"]), zone, mh, next_keys_borsh)


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, os.path.join(ROOT, path))
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def read(path):
    return open(os.path.join(ROOT, path), encoding="utf-8").read()


# Copies the public export (scripts/export-public.sh) holds back: checked where they are, skipped by name where not.
HELD_BACK = {"public-demo/claim-own.sh", "modules/tools/make-relayed-claim-vector.py",
             "modules/tools/make-bridge-code-vectors.py", "modules/tools/make-public-burn-vector.py"}


class Table(unittest.TestCase):
    def test_every_protocol_has_every_field(self):
        for name, p in TABLE.items():
            for k in KEYS:
                self.assertIn(k, p, "%s.%s" % (name, k))
            self.assertEqual(p["tag"], name)
            self.assertRegex(p["commit"], r"^[0-9a-f]{40}$")
            for k in KEYS:
                if k.endswith("_prefix") and p[k] is not None:
                    self.assertLessEqual(len(p[k].encode()), 32, "%s.%s" % (name, k))
            self.assertIn(p["signature_zone"], ("none", "genesis-zone"))
            if p["signature_zone"] == "genesis-zone":
                self.assertTrue(p["genesis_zone_domain"] and p["zone_rpc"], name)

    def test_v041_is_v040_plus_pr_1168_and_1165(self):
        a, b = TABLE["v0.4.0"], TABLE["v0.4.1"]
        changed = {k for k in KEYS if a[k] != b[k]}
        self.assertEqual(changed, {"tag", "commit", "keyed_prefix_public", "keyed_prefix_privacy", "signature_zone",
                                   "genesis_zone_domain", "zone_rpc", "genesis_salt", "privacy_circuit_id"})

    def test_every_network_profile_names_a_listed_protocol(self):
        profiles = glob.glob(os.path.join(NET, "*.json"))
        profiles = [p for p in profiles if not p.endswith("lez-protocols.json")]
        self.assertTrue(profiles)
        for path in profiles:
            prof = json.load(open(path))
            self.assertEqual(prof["name"] + ".json", os.path.basename(path), path)
            for k, v in (prof.get("programs") or {}).items():
                self.assertIn(k, ("bridge", "token", "attest", "attest_probe"), path)
                self.assertRegex(v, r"^([1-9A-HJ-NP-Za-km-z]{32,44})?$", "%s programs.%s" % (path, k))
            if not prof["lez_protocol"]:
                # not published yet: nothing else may be filled in either (every consumer refuses it)
                self.assertEqual([k for k in ("lez_rpc", "channel_id", "lez_zone_id") if prof.get(k)], [], path)
                self.assertFalse(any((prof.get("programs") or {}).values()), path)
                continue
            self.assertIn(prof["lez_protocol"], TABLE, path)
            for k in ("channel_id", "lez_zone_id"):
                v = prof.get(k) or ""
                self.assertRegex(v, r"^(0x[0-9a-f]{64})?$", "%s %s" % (path, k))
            if TABLE[prof["lez_protocol"]]["signature_zone"] == "none":
                self.assertEqual(prof.get("lez_zone_id") or "", "", "%s: this protocol signs no zone" % path)


class Vectors(unittest.TestCase):
    def setUp(self):
        self.files = sorted(glob.glob(os.path.join(NET, "vectors", "lez-*.json")))
        self.assertTrue(self.files)

    def test_vectors_recompute_from_the_table(self):
        for path in self.files:
            v = json.load(open(path))
            proto = v["protocol"]
            p = TABLE[proto]
            self.assertEqual(v["privacy_circuit_id"], p["privacy_circuit_id"], path)
            for c in v["pda"]:
                self.assertEqual(sha(p32(p["pda_prefix"]), bytes.fromhex(c["program"]), bytes.fromhex(c["seed"])).hex(), c["id"])
            for c in v["public_account"]:
                self.assertEqual(public_account_raw(proto, bytes.fromhex(c["pk"])).hex(), c["account_id"])
                self.assertEqual(sha(p32(p["key_commitment_prefix"]), bytes.fromhex(c["pk"])).hex(), c["key_commitment"])
            k = v["keyed_public"]
            for c in k["cases"]:
                self.assertEqual(keyed_message(proto, bytes.fromhex(c["zone"]), bytes.fromhex(k["message_borsh"]),
                                               bytes.fromhex(k["next_keys_borsh"])).hex(), c["message_with_keys"])
            if p["signature_zone"] != "genesis-zone":
                self.assertFalse(v.get("genesis_zone"), path)
                continue
            g = v.get("genesis_zone")
            self.assertTrue(g, "%s: genesis_zone (recorded from a live chain) is missing" % path)
            want = sha(p["genesis_zone_domain"].encode(), bytes.fromhex(g["channel_id"][2:]), bytes.fromhex(g["genesis_hash"][2:]))
            self.assertEqual("0x" + want.hex(), g["zone"], path)


class Copies(unittest.TestCase):
    """Each hand-written copy equals the table (all listed protocols agree on these values)."""

    def same_everywhere(self, key):
        values = {p[key] for p in TABLE.values() if p[key] is not None}
        self.assertEqual(len(values), 1, key)
        return values.pop()

    def test_python_services_carry_the_table(self):
        for name, path in (("faucet", "public-demo/faucet/faucet.py"), ("fee_grants", "public-demo/attester/fee-grants.py")):
            m = load(name, path)
            self.assertEqual(set(m.LEZ_PROTOCOLS), set(TABLE), path)
            for proto, sub in m.LEZ_PROTOCOLS.items():
                for k, val in sub.items():
                    self.assertEqual(val, TABLE[proto][k], "%s %s.%s" % (path, proto, k))
            v = json.load(open(os.path.join(NET, "vectors", "lez-v0.4.1.json")))
            for c in v["public_account"]:
                self.assertEqual(m.public_account_raw(bytes.fromhex(c["pk"]), "v0.4.1").hex(), c["account_id"], path)
            pk = bytes(range(32))
            self.assertEqual(m.public_account_raw(pk, "v0.4.0-rc3"), sha(p32(TABLE["v0.4.0-rc3"]["public_prefix"]), pk))

    def test_pda_prefix_copies(self):
        pda = self.same_everywhere("pda_prefix")
        files = ["public-demo/claim-own.sh", "public-demo/attester/fee-grants.py", "scripts/verify-evidence.py",
                 "modules/tools/make-relayed-claim-vector.py", "modules/tools/make-bridge-code-vectors.py",
                 "modules/tools/make-public-burn-vector.py", "modules/lez_bridge/rust-lib/src/lez.rs",
                 "web/deposit/src/lib/bridge-code.js", "web/deposit/src/lib/lns.js"]
        for f in files:
            if f in HELD_BACK and not os.path.exists(os.path.join(ROOT, f)):
                with self.subTest(f):
                    self.skipTest(f"not in this copy (the public export holds back {f})")
                continue
            found = re.findall(r"/LEE/v\d+\.\d+/AccountId/PDA/", read(f))
            if f.endswith("fee-grants.py"):
                found = found or [pda]  # taken from LEZ_PROTOCOLS
            self.assertTrue(found, f)
            self.assertEqual(set(found), {pda}, f)

    def test_module_and_outbound_copies(self):
        lez_rs = read("modules/lez_bridge/rust-lib/src/lez.rs")
        self.assertIn(self.same_everywhere("stake_config_seed"), lez_rs)
        self.assertIn(TABLE["v0.4.1"]["system_upgrader_name_prefix"], lez_rs)
        wire = read("lez-bridge/outbound/core/src/wire.rs")
        self.assertIn('b"%s' % self.same_everywhere("block_hash_prefix"), wire)
        core = read("lez-bridge/outbound/core/src/lib.rs")
        v041 = re.search(r"PRIVACY_PRESERVING_CIRCUIT_ID_V041: \[u8; 32\] = \[([^\]]*)\]", core).group(1)
        self.assertEqual(bytes(int(x, 16) for x in re.findall(r"0x([0-9a-f]{2})", v041)).hex(), TABLE["v0.4.1"]["privacy_circuit_id"])

    def test_registries_agree_with_their_network_profiles(self):
        profiles = {}
        for path in glob.glob(os.path.join(NET, "*.json")):
            if not path.endswith("lez-protocols.json"):
                prof = json.load(open(path))
                profiles[prof["name"]] = prof
        mod = json.load(open(os.path.join(ROOT, "modules/lez_bridge/rust-lib/deployments.json")))
        for d in mod["deployments"]:
            self.assertIn(d.get("lez_protocol"), TABLE, d["name"])
            net = d.get("lez_network")
            if not net:
                continue
            prof = profiles[net]
            self.assertEqual(d["lez_protocol"], prof["lez_protocol"], d["name"])
            self.assertEqual(d["lez_rpc"], prof["lez_rpc"], d["name"])
            self.assertEqual(d.get("lez_zone_id") or "", prof.get("lez_zone_id") or "", d["name"])
            chain = ((d.get("bridge") or {}).get("lez_chain_id") or "").lower()
            if chain and prof.get("channel_id"):
                self.assertEqual(chain, prof["channel_id"].lower(), "%s: its bridge code's LEZ chain is the profile's channel" % d["name"])
            for k, role in (("bridge_program", "bridge"), ("token_program", "token")):
                pinned = (prof.get("programs") or {}).get(role)
                if pinned:
                    self.assertEqual(d[k], pinned, d["name"])
        js = read("web/deposit/src/lib/deployments.js")
        blocks = re.findall(r"lez: \{ network: '([^']*)', protocol: '([^']+)', signingZone: '([^']*)' \}", js)
        self.assertTrue(blocks)
        for net, proto, zone in blocks:
            self.assertIn(proto, TABLE)
            if net:
                self.assertEqual(proto, profiles[net]["lez_protocol"], net)
                self.assertEqual(zone, profiles[net].get("lez_zone_id") or "", net)

    def test_module_and_build_scripts_know_the_buildable_releases(self):
        config = read("modules/lez_bridge/rust-lib/src/config.rs")
        listed = re.search(r"pub const LEZ_PROTOCOLS: \[&str; \d+\] = \[([^\]]*)\]", config).group(1)
        self.assertEqual(sorted(re.findall(r'"([^"]+)"', listed)), sorted(TABLE), "config.rs LEZ_PROTOCOLS")
        buildable = sorted(t for t in TABLE if not t.endswith("-rc3"))
        for f in ("lez-bridge/cli/build.rs", "lez-bridge/outbound/core/build.rs"):
            arms = sorted(re.findall(r'^\s*"(v[0-9.]+)" =>', read(f), re.M))
            self.assertEqual(arms, buildable, f)
        versions = read("VERSIONS.toml")
        for t in buildable:
            self.assertRegex(versions, r'\[lez\.[^\]]+\]\ntag = \{ v = "%s", ' % re.escape(t))
            self.assertIn(TABLE[t]["commit"], versions, t)


if __name__ == "__main__":
    unittest.main(verbosity=1)
