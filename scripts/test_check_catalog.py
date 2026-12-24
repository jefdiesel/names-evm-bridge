#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests for scripts/check-catalog.py (stdlib unittest, offline).

    python3 -I -B scripts/test_check_catalog.py

Each test writes a small catalog into a temp dir (an index, packages as gzip tars, the workflows folder) and runs
the checker on it with --index and --workflows, as a subprocess.
"""

import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest

CHECKER = os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-catalog.py")
PLATS = ("darwin-arm64", "linux-amd64", "linux-arm64")

SHARED = """jobs:
  release:
    uses: logos-co/logos-modules-release-action/.github/workflows/release.yml@v1
"""


def release_yml(path):
    return f"""on:
  workflow_dispatch:
jobs:
  release:
    uses: ./.github/workflows/_release-module.yml
    with:
      module_path: {path}
"""


def package(name, version="0.1.0", kind="core", drop_variant=None, manifest_name=None):
    main = {p: f"{name}_plugin.{'dylib' if p.startswith('darwin') else 'so'}" for p in PLATS} if kind == "core" else {}
    manifest = {"name": manifest_name or name, "version": version, "type": kind, "main": main,
                "hashes": {f"variants/{p}": "00" * 32 for p in PLATS}}
    if kind != "core":
        manifest["view"] = "qml/Main.qml"
    files = {"manifest.json": json.dumps(manifest).encode()}
    for p in PLATS:
        if p == drop_variant:
            continue
        entry = main.get(p) or manifest["view"]
        files[f"variants/{p}/{entry}"] = b"x"
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        for n, data in files.items():
            info = tarfile.TarInfo(n)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return buf.getvalue(), manifest


class CatalogTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.wf = os.path.join(self.dir, "workflows")
        os.makedirs(self.wf)
        self.packages = []
        with open(os.path.join(self.wf, "_release-module.yml"), "w") as f:
            f.write(SHARED)

    def tearDown(self):
        self.tmp.cleanup()

    def add(self, name, data=None, manifest=None, size=None, sha=None, workflow_path=None, **kw):
        if data is None:
            data, manifest = package(name, **kw)
        path = os.path.join(self.dir, f"{name}.lgx")
        with open(path, "wb") as f:
            f.write(data)
        self.packages.append({"name": name, "versions": [{
            "releasedAt": "2026-11-28T00:00:00Z", "publisherRef": f"{name}-v0.1.0", "url": "file://" + path,
            "size": len(data) if size is None else size,
            "sha256": hashlib.sha256(data).hexdigest() if sha is None else sha,
            "manifest": manifest or {"version": "0.1.0"}}]})
        with open(os.path.join(self.wf, f"release-{name}.yml"), "w") as f:
            f.write(release_yml(workflow_path or f"submodules/names-evm-bridge/modules/{name}"))

    def run_check(self, *modules):
        index = os.path.join(self.dir, "index.json")
        with open(index, "w") as f:
            json.dump({"schemaVersion": 2, "repositoryName": "t", "generatedAt": "now", "packages": self.packages}, f)
        r = subprocess.run([sys.executable, "-I", "-B", CHECKER, "--index", index, "--workflows", self.wf, *modules],
                           capture_output=True, text=True, timeout=60)
        return r.returncode, r.stdout

    def assertFails(self, code, out, text):
        self.assertEqual(code, 1, out)
        self.assertIn("CATALOG NOT OK", out)
        self.assertTrue(any(line.startswith("FAIL") and text in line for line in out.splitlines()), out)

    def test_good_core_and_qml_modules_pass(self):
        self.add("lez_bridge")
        self.add("lez_bridge_ui", kind="ui_qml")
        code, out = self.run_check("lez_bridge", "lez_bridge_ui")
        self.assertEqual(code, 0, out)
        self.assertIn("CATALOG OK", out)
        self.assertNotIn("FAIL", out)
        self.assertIn("variant linux-arm64 built (qml/Main.qml)", out)

    def test_wrong_sha256_fails(self):
        self.add("lez_bridge", sha="ab" * 32)
        self.assertFails(*self.run_check("lez_bridge"), "sha256")

    def test_wrong_size_fails(self):
        self.add("lez_bridge", size=1)
        self.assertFails(*self.run_check("lez_bridge"), "size")

    def test_missing_variant_fails(self):
        self.add("lez_bridge", drop_variant="linux-arm64")
        code, out = self.run_check("lez_bridge")
        self.assertFails(code, out, "variant linux-arm64 missing")
        self.assertIn("PASS lez_bridge: variant linux-amd64 built", out)

    def test_manifest_of_another_module_fails(self):
        self.add("lez_bridge", manifest_name="other")
        self.assertFails(*self.run_check("lez_bridge"), "manifest names 'other'")

    def test_version_differs_from_index_fails(self):
        data, _ = package("lez_bridge", version="0.2.0")
        self.add("lez_bridge", data=data, manifest={"version": "0.1.0"})
        self.assertFails(*self.run_check("lez_bridge"), "manifest version '0.2.0'")

    def test_not_a_tar_fails(self):
        self.add("lez_bridge", data=b"not a package", manifest={"version": "0.1.0"})
        self.assertFails(*self.run_check("lez_bridge"), "not a readable gzip tar")

    def test_module_not_in_index_fails(self):
        self.add("lez_bridge")
        self.assertFails(*self.run_check("lez_light_client"), "lez_light_client: not in the catalog index")

    def test_shared_workflow_without_the_release_action_fails(self):
        self.add("lez_bridge")
        with open(os.path.join(self.wf, "_release-module.yml"), "w") as f:
            f.write("jobs:\n  release:\n    uses: someone/else/.github/workflows/release.yml@v1\n")
        self.assertFails(*self.run_check("lez_bridge"), "does not use logos-co/logos-modules-release-action/")

    def test_release_workflow_for_another_module_fails(self):
        self.add("lez_bridge", workflow_path="submodules/names-evm-bridge/modules/lez_bridge_ui")
        self.assertFails(*self.run_check("lez_bridge"), "builds submodules/names-evm-bridge/modules/lez_bridge_ui")

    def test_missing_release_workflow_fails(self):
        self.add("lez_bridge")
        os.remove(os.path.join(self.wf, "release-lez_bridge.yml"))
        self.assertFails(*self.run_check("lez_bridge"), "has no release-lez_bridge.yml")

    def test_unreadable_index_fails(self):
        r = subprocess.run([sys.executable, "-I", "-B", CHECKER, "--index", os.path.join(self.dir, "none.json"),
                            "--workflows", self.wf, "lez_bridge"], capture_output=True, text=True, timeout=60)
        self.assertEqual(r.returncode, 1, r.stdout)
        self.assertIn("cannot read the catalog index", r.stdout)


if __name__ == "__main__":
    unittest.main()
