#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Check that modules are published in the team's module catalog, built with logos-modules-release-action.

    python3 -I -B scripts/check-catalog.py lez_bridge lez_bridge_ui      # RFP-022 U10, Sup3
    python3 -I -B scripts/check-catalog.py lez_light_client              # RFP-021 Sup9, Sup10
    python3 -I -B scripts/check-catalog.py --index FILE_OR_URL --workflows DIR MODULE...   # another copy

For each MODULE, from the catalog's published index (default: the public catalog jefdiesel/logos-modules):
  - the index lists it, and its newest version names a package URL, a size and a sha256;
  - the package downloads, and its size and sha256 equal the index's;
  - the package (a gzip tar) holds manifest.json with the same name and version, and for each of darwin-arm64,
    linux-amd64 and linux-arm64 (macOS and Linux) a variant folder that holds the module's entry (a core module's
    plugin library, the manifest's `main` for that platform; a QML module's `view`) and has a hash in the manifest;
  - the catalog's release-MODULE.yml calls the shared _release-module.yml, and that one calls
    logos-co/logos-modules-release-action.
It also prints, as INFO, the version this tree's modules/MODULE/metadata.json has, when it is not the published one.

Reads the network (GitHub releases and raw files; no sign-in). Nothing is extracted to disk. Prints one PASS or
FAIL line per check, then CATALOG OK or CATALOG NOT OK; exits 0, 1 (a check failed) or 2 (bad arguments).
"""

import argparse
import hashlib
import io
import json
import re
import sys
import tarfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CATALOG_REPO = "jefdiesel/logos-modules"
INDEX_URL = f"https://github.com/{CATALOG_REPO}/releases/download/index/index.json"
PLATFORMS = ("darwin-arm64", "linux-amd64", "linux-arm64")
RELEASE_ACTION = "logos-co/logos-modules-release-action/"
MAX_BYTES = 256 * 1024 * 1024


def fetch(url: str) -> bytes:
    if "://" not in url:
        return Path(url).read_bytes()
    req = urllib.request.Request(url, headers={"User-Agent": "check-catalog"})
    with urllib.request.urlopen(req, timeout=120) as r:
        data = r.read(MAX_BYTES + 1)
    if len(data) > MAX_BYTES:
        raise ValueError(f"{url} is larger than {MAX_BYTES} bytes")
    return data


def newest(entry: dict) -> dict:
    versions = entry.get("versions") or []
    if not versions:
        return {}
    return max(versions, key=lambda v: str(v.get("releasedAt", "")))


def check_package(module: str, version: dict, data: bytes) -> list:
    """(ok, text) results for one downloaded package against its index entry."""
    out = []
    size, sha = version.get("size"), version.get("sha256")
    digest = hashlib.sha256(data).hexdigest()
    out.append((size == len(data), f"{module}: size {len(data)} bytes, index says {size}"))
    out.append((sha == digest, f"{module}: sha256 {digest[:16]}..., index says {str(sha)[:16]}..."))
    try:
        tar = tarfile.open(fileobj=io.BytesIO(data), mode="r:gz")
        names = set(n.rstrip("/") for n in tar.getnames())
        member = tar.extractfile("manifest.json") if "manifest.json" in names else None
        manifest = json.loads(member.read()) if member else None
    except (tarfile.TarError, OSError, ValueError, EOFError) as e:
        out.append((False, f"{module}: the package is not a readable gzip tar ({e})"))
        return out
    if not isinstance(manifest, dict):
        out.append((False, f"{module}: the package holds no manifest.json"))
        return out
    want_version = (version.get("manifest") or {}).get("version")
    out.append((manifest.get("name") == module, f"{module}: manifest names {manifest.get('name')!r}"))
    out.append((want_version is not None and manifest.get("version") == want_version,
                f"{module}: manifest version {manifest.get('version')!r}, index says {want_version!r}"))
    hashes = manifest.get("hashes") or {}
    main = manifest.get("main") if isinstance(manifest.get("main"), dict) else {}
    for plat in PLATFORMS:
        # A core module's entry is its plugin library (`main`, per platform); a QML module's is its `view`.
        entry = main.get(plat) or manifest.get("view")
        has = bool(entry) and f"variants/{plat}/{entry}" in names and bool(hashes.get(f"variants/{plat}"))
        out.append((has, f"{module}: variant {plat} " + (f"built ({entry})" if has else f"missing ({entry or 'no entry named'})")))
    return out


def check_workflows(module: str, release_yml, shared_yml) -> list:
    out = []
    if release_yml is None:
        out.append((False, f"{module}: the catalog has no release-{module}.yml"))
    else:
        calls = re.search(r"^\s*uses:\s*\./\.github/workflows/_release-module\.yml\s*$", release_yml, re.M)
        path = re.search(r"^\s*module_path:\s*(\S+)\s*$", release_yml, re.M)
        ok_path = bool(path) and path.group(1).rstrip("/").endswith("/" + module)
        out.append((bool(calls), f"{module}: release-{module}.yml " + ("calls _release-module.yml" if calls else "does not call _release-module.yml")))
        out.append((ok_path, f"{module}: release-{module}.yml builds {path.group(1) if path else 'no module_path'}"))
    if shared_yml is None:
        out.append((False, f"{module}: the catalog has no _release-module.yml"))
    else:
        uses = re.search(r"^\s*uses:\s*(" + re.escape(RELEASE_ACTION) + r"\S+)\s*$", shared_yml, re.M)
        out.append((bool(uses), f"{module}: _release-module.yml " + (f"uses {uses.group(1)}" if uses else f"does not use {RELEASE_ACTION}")))
    return out


def read_workflow(src: str, name: str):
    try:
        if "://" in src:
            return fetch(f"{src.rstrip('/')}/{name}").decode()
        p = Path(src) / name
        return p.read_text() if p.is_file() else None
    except (OSError, ValueError, UnicodeDecodeError):
        return None


def tree_version(module: str):
    for p in sorted(ROOT.glob(f"modules/{module}/metadata.json")):
        try:
            return json.loads(p.read_text()).get("version")
        except (OSError, ValueError):
            return None
    return None


def main(argv) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("modules", nargs="+")
    ap.add_argument("--index", default=INDEX_URL, help="the catalog index: a URL or a file")
    ap.add_argument("--workflows", default=f"https://raw.githubusercontent.com/{CATALOG_REPO}/main/.github/workflows",
                    help="the catalog's workflows folder: a URL or a folder")
    a = ap.parse_args(argv)
    try:
        index = json.loads(fetch(a.index))
        packages = {p["name"]: p for p in index["packages"]}
    except (OSError, ValueError, KeyError, TypeError) as e:
        print(f"FAIL cannot read the catalog index {a.index}: {e}")
        print("CATALOG NOT OK")
        return 1
    print(f"catalog {index.get('repositoryName')} index generated {index.get('generatedAt')}")
    shared = read_workflow(a.workflows, "_release-module.yml")
    results = []
    for module in a.modules:
        entry = packages.get(module)
        if entry is None:
            results.append((False, f"{module}: not in the catalog index"))
            continue
        version = newest(entry)
        url = version.get("url")
        if not url:
            results.append((False, f"{module}: the index names no package"))
            continue
        try:
            data = fetch(url)
        except (OSError, ValueError) as e:
            results.append((False, f"{module}: cannot download {url}: {e}"))
            continue
        results.extend(check_package(module, version, data))
        results.extend(check_workflows(module, read_workflow(a.workflows, f"release-{module}.yml"), shared))
        published = (version.get("manifest") or {}).get("version")
        here = tree_version(module)
        if here and here != published:
            print(f"INFO {module}: published {published} ({version.get('publisherRef')}); this tree has {here}")
    for ok, text in results:
        print(("PASS " if ok else "FAIL ") + text)
    good = all(ok for ok, _ in results)
    print("CATALOG OK" if good else "CATALOG NOT OK")
    return 0 if good else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
