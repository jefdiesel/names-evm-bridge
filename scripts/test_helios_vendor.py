#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""RFP-021 Reliability 6: what we take from Helios unchanged and what we changed, checked against the code.

`lez-bridge/attest/vendor/helios-consensus-core/` vendors Helios's `consensus-core` at rev 2af9b41 with a patch
recorded in its `SPIKE-PATCH.diff` (plain `diff` hunks; a `# --- src/<file>` line starts each later file's section,
the first section is `src/consensus_core.rs`). This test holds:
- every vendored file the patch does not touch is byte-identical to Helios (sha256 in
  `scripts/testdata/helios-2af9b41.sha256`, read from that rev);
- undoing the patch's hunks turns each patched file back into Helios's, so the patch is the whole change;
- every function the patch adds or changes is named in `docs/rfp/REUSE.md` §2 ("Changed (ours to audit)");
- the light-client module's copy (`modules/lez_light_client/rust-lib/vendor/helios-consensus-core/`) is the same.

Stdlib only, offline:  python3 -I -B scripts/test_helios_vendor.py
"""
import hashlib
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VENDOR = "lez-bridge/attest/vendor/helios-consensus-core"
MODULE_COPY = "modules/lez_light_client/rust-lib/vendor/helios-consensus-core"
UPSTREAM = "scripts/testdata/helios-2af9b41.sha256"
REUSE = "docs/rfp/REUSE.md"
FIRST_SECTION = "src/consensus_core.rs"
OURS = {"Cargo.toml", "SPIKE-PATCH.diff"}  # the crate's own manifest and the patch record
HUNK = re.compile(r"^(\d+)(?:,(\d+))?([acd])(\d+)(?:,(\d+))?$")
FN = re.compile(r"^\s*(?:pub(?:\([a-z]+\))?\s+)?(?:const\s+)?fn\s+(\w+)")


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def upstream_hashes(text: str) -> dict:
    out = {}
    for line in text.splitlines():
        if line.strip() and not line.startswith("#"):
            h, path = line.split(None, 1)
            out[path.strip()] = h
    return out


def patch_sections(text: str) -> dict:
    """{file: [hunk lines]} from the patch record."""
    sections, cur = {FIRST_SECTION: []}, FIRST_SECTION
    for line in text.splitlines():
        m = re.match(r"^# --- (\S+)$", line)
        if m:
            cur = m.group(1)
            if cur in sections:
                raise AssertionError(f"{cur} has two sections")
            sections[cur] = []
        elif line.startswith("#") or not line.strip():
            continue
        else:
            sections[cur].append(line)
    return {f: h for f, h in sections.items() if h}


def hunks(lines: list) -> list:
    """[(kind, old_lo, old_hi, new_lo, new_hi, old_lines, new_lines)] of plain `diff` hunks."""
    out, i = [], 0
    while i < len(lines):
        m = HUNK.match(lines[i])
        if not m:
            raise AssertionError(f"not a hunk header: {lines[i]!r}")
        a1, a2, kind, b1, b2 = m.groups()
        a1, b1 = int(a1), int(b1)
        a2, b2 = int(a2 or a1), int(b2 or b1)
        i += 1
        old, new = [], []
        while i < len(lines) and lines[i].startswith("< "):
            old.append(lines[i][2:])
            i += 1
        if i < len(lines) and lines[i] == "---":
            i += 1
        while i < len(lines) and lines[i].startswith("> "):
            new.append(lines[i][2:])
            i += 1
        want_old = 0 if kind == "a" else a2 - a1 + 1
        want_new = 0 if kind == "d" else b2 - b1 + 1
        if len(old) != want_old or len(new) != want_new:
            raise AssertionError(f"hunk {m.group(0)}: {len(old)} old and {len(new)} new lines")
        out.append((kind, a1, a2, b1, b2, old, new))
    return out


def unpatch(patched: list, hs: list) -> list:
    """The file before the patch, from the file after it; checks each hunk's new side is there."""
    lines = list(patched)
    for kind, _a1, _a2, b1, b2, old, new in sorted(hs, key=lambda h: h[3], reverse=True):
        if kind == "d":  # old lines were deleted after new line b1
            lines[b1:b1] = old
            continue
        if lines[b1 - 1 : b2] != new:
            raise AssertionError(f"hunk at new line {b1}: the file does not hold the patch's lines")
        lines[b1 - 1 : b2] = old
    return lines


def changed_functions(patched: list, hs: list) -> set:
    """Every function the patch adds (defined in an added line) or changes (a changed line inside it)."""
    names = set()
    for kind, _a1, _a2, b1, b2, _old, new in hs:
        for line in new:
            m = FN.match(line)
            if m:
                names.add(m.group(1))
        at = b1 if kind == "d" else b1  # the first touched line on the new side
        for n in range(min(at, len(patched)) - 1, -1, -1):
            m = FN.match(patched[n])
            if m:
                names.add(m.group(1))
                break
            if patched[n].startswith("}"):  # top level: between functions (an item added outside one)
                break
    return names


def section(text: str, heading: str):
    m = re.search(rf"^## {re.escape(heading)}.*?$(.*?)(?=^## |\Z)", text, re.M | re.S)
    return m.group(1) if m else None


def problems(vendor_dir: Path, upstream: dict, patch_text: str, reuse_text: str) -> list:
    probs = []
    files = {str(p.relative_to(vendor_dir)) for p in vendor_dir.rglob("*") if p.is_file()}
    sections = patch_sections(patch_text)
    for f in sorted(files - OURS):
        if f not in upstream:
            probs.append(f"{f}: vendored but not a Helios file at this rev")
    for f in sorted(set(upstream) - files):
        probs.append(f"{f}: a Helios file the vendored copy lacks")
    changed = set()
    for f in sorted(set(upstream) & files):
        data = (vendor_dir / f).read_bytes()
        if f not in sections:
            if sha(data) != upstream[f]:
                probs.append(f"{f}: differs from Helios but the patch record has no section for it")
            continue
        text = data.decode("utf-8")
        lines = text.split("\n")
        try:
            hs = hunks(sections[f])
            before = "\n".join(unpatch(lines, hs))
        except AssertionError as e:
            probs.append(f"{f}: {e}")
            continue
        if sha(before.encode("utf-8")) != upstream[f]:
            probs.append(f"{f}: undoing the patch does not give Helios's file: the patch record is not the whole change")
        changed |= changed_functions(lines, hs)
    for f in sorted(set(sections) - files):
        probs.append(f"the patch record has a section for {f}, which is not vendored")
    sec = section(reuse_text, "2. Changed")
    if sec is None:
        return probs + [f"{REUSE} has no '## 2. Changed' section"]
    for name in sorted(changed):
        if f"`{name}`" not in sec:
            probs.append(f"{REUSE} §2 does not name `{name}`, which the patch adds or changes")
    if not changed:
        probs.append("the patch changes no function")
    return probs


class HeliosVendor(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.upstream = upstream_hashes((ROOT / UPSTREAM).read_text(encoding="utf-8"))
        cls.patch = (ROOT / VENDOR / "SPIKE-PATCH.diff").read_text(encoding="utf-8")
        cls.reuse = (ROOT / REUSE).read_text(encoding="utf-8")

    def test_rfp021_r6_vendored_helios_is_upstream_plus_the_recorded_patch_and_reuse_names_every_change(self):
        self.assertEqual(problems(ROOT / VENDOR, self.upstream, self.patch, self.reuse), [])
        sections = patch_sections(self.patch)
        self.assertEqual(sorted(sections), ["src/consensus_core.rs", "src/lib.rs", "src/proof.rs"])

    def test_the_light_client_modules_copy_is_the_same(self):
        base, copy = ROOT / VENDOR, ROOT / MODULE_COPY
        if not copy.is_dir():
            self.skipTest(f"{MODULE_COPY} is not in this copy")
        a = {str(p.relative_to(base)): sha(p.read_bytes()) for p in base.rglob("*") if p.is_file()}
        b = {str(p.relative_to(copy)): sha(p.read_bytes()) for p in copy.rglob("*") if p.is_file()}
        self.assertEqual(a, b)

    def test_the_check_fails_on_an_unrecorded_change_or_an_unnamed_function(self):
        import shutil
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            v = Path(d) / "v"
            shutil.copytree(ROOT / VENDOR, v)
            # an edit to an unpatched file
            p = v / "src/utils.rs"
            p.write_text(p.read_text(encoding="utf-8") + "\n// changed\n", encoding="utf-8")
            self.assertTrue(any("utils.rs" in x for x in problems(v, self.upstream, self.patch, self.reuse)))
            shutil.copy(ROOT / VENDOR / "src/utils.rs", p)
            # an edit to a patched file that the patch record does not hold
            p = v / "src/proof.rs"
            p.write_text(p.read_text(encoding="utf-8").replace("is_root_proof_valid(", "is_root_proof_valid (", 1), encoding="utf-8")
            self.assertTrue(any("proof.rs" in x for x in problems(v, self.upstream, self.patch, self.reuse)))
            shutil.copy(ROOT / VENDOR / "src/proof.rs", p)
            self.assertEqual(problems(v, self.upstream, self.patch, self.reuse), [])
            # a vendored file Helios does not have
            (v / "src/extra.rs").write_text("", encoding="utf-8")
            self.assertTrue(any("extra.rs" in x for x in problems(v, self.upstream, self.patch, self.reuse)))
        # REUSE.md no longer naming a changed function
        for name in ["verify_generic_update_with", "sync_committee_root"]:
            reuse = self.reuse.replace(f"`{name}`", name)
            self.assertTrue(any(name in x for x in problems(ROOT / VENDOR, self.upstream, self.patch, reuse)), name)


if __name__ == "__main__":
    unittest.main()
