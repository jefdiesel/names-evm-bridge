# SPDX-License-Identifier: MIT OR Apache-2.0
"""Writes testdata/journal-vectors.json: the journals `l1sig-witness check` prints for the witness files.
vault/test/L1SigGateVector.t.sol feeds these exact bytes to the gate; tests/witness_json.rs checks the
Rust output still equals them. Usage: python3 -I make-journal-vectors.py <l1sig-witness binary>"""
import json
import os
import subprocess
import sys

DATA = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "testdata")
CASES = {
    "rotation": "witness-synth-rotation.json",
    "equivocation": "witness-synth-equivocation.json",
    "checkpoint": "witness-synth-size.json",
    "checkpoint_real": "witness-real-hyp-t2.json",
    "checkpoint_run3": "witness-real-run3-t3.json",
    "post": "witness-synth-post.json",
}
doc = {"what": "Journals l1sig_core::aux_journal commits for the witness files (l1sig-witness check); "
               "vault/test/L1SigGateVector.t.sol feeds these exact bytes to L1SigGate, tests/witness_json.rs checks "
               "the Rust output equals them. Written by tools/make-journal-vectors.py."}
for k, f in CASES.items():
    out = subprocess.run([sys.argv[1], "check", os.path.join(DATA, f)], capture_output=True, text=True, check=True).stdout
    line = [x for x in out.splitlines() if x.startswith("ACCEPTED")][0]
    doc[k] = {"witness": f, "journal": line.split()[-1]}
with open(os.path.join(DATA, "witness-synth-rotation.json")) as fh:
    doc["keys"] = json.load(fh)["committee"]["keys"]
with open(os.path.join(DATA, "journal-vectors.json"), "w") as fh:
    json.dump(doc, fh, indent=1)
    fh.write("\n")
print({k: len(v["journal"]) // 2 for k, v in doc.items() if isinstance(v, dict)})
