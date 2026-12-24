#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# set-lez-version.sh: move the whole tree to one LEZ release in one step (no build, no network).
#
#   scripts/set-lez-version.sh v0.4.1        # or v0.4.0
#   scripts/set-lez-version.sh --check v0.4.1   # say what it would change, change nothing
#   scripts/set-lez-version.sh --verify         # exit 1 unless the tree is wholly on one release
#                                               # (its cli/Cargo.toml tag): what e2e-ci.sh runs first
#   scripts/set-lez-version.sh --save-locks     # after resolving the locks of the tree's release on a
#                                               # build host: keep them in networks/locks/
#
# The bridge's Rust (the CLI, the outbound host, the guests) links ONE LEZ tag: the wallet, the
# message encodings and the privacy circuit are compiled in, and a guest's image id changes with every
# LEZ tag (the tag is baked into the ELF). So a LEZ release is chosen here, then built, then its
# image ids are pinned at deploy time (deploy/RUNBOOK.md (not published)). Everything that does not need a rebuild
# (the deposit page, the module's registry, the Python services, the network profiles) reads
# networks/lez-protocols.json at run time instead.
#
# It moves together, from networks/lez-protocols.json (tag, commit):
#   - every LEZ `tag = "..."` in the tree's Cargo.toml files (lez-bridge/**; not fixtures, colab/ (not published), attest-spike/);
#   - every Cargo.lock that names LEZ. A PINNED lock (one with copies networks/locks/<dir, / as .>.<tag>.Cargo.lock,
#     today only lez-bridge/Cargo.lock: lez-bridge.v0.4.0.Cargo.lock, lez-bridge.v0.4.1.Cargo.lock) is replaced by
#     the tag's copy: the CLI pulls more of LEZ than lee_core, and its other git dependencies move with the tag
#     (v0.4.1 brings zone-sdk 0.2.1 and logos-blockchain 0.4.0), so no rewrite of its lines can produce it; a
#     missing copy for the tag is an error. Every other lock only names lee_core, whose dependencies are the same
#     in v0.4.0 and v0.4.1: its LEZ source lines are rewritten (`?tag=<tag>#<commit>`), which `cargo metadata
#     --locked` accepts (checked for both tags on the build host, 2026-12-01). A new LEZ release whose lee_core
#     moves its dependencies needs a pinned copy there too: switch with --no-locks, resolve that workspace
#     (`cargo metadata --format-version 1` in its directory, never `cargo update`), check the diff touches only
#     what the tag moves, copy it to networks/locks/ under the name above, and the same for the other tags;
#   --save-locks refreshes the current tag's copies of the pinned locks (after a dependency change: then
#     switch to the other tag, resolve, --save-locks there too);
#   - VERSIONS.toml `lez_build` and `[judge_demo].kit_commit`, and the KIT_COMMIT defaults of
#     scripts/e2e-ci.sh, scripts/judge-demo.sh and .github/workflows/e2e.yml (the local test chain is
#     the same LEZ release as the client).
# Every new file content is computed and checked first; only then is anything written, so a failure
# leaves the tree as it was (a half-switched tree failed `--locked` builds on 2026-11-30).
# The build scripts (lez-bridge/cli/build.rs, lez-bridge/outbound/core/build.rs) read the tag and select
# the release's code paths (zone-bound signatures, the privacy circuit id); an unknown tag fails the build.
# Then: node scripts/check-versions.mjs, a build, the tests (AGENTS.md "Version alignment").
set -euo pipefail
export LC_ALL=C
REPO=$(cd "$(dirname "$0")/.." && pwd)
MODE=switch
case "${1:-}" in
  --check) MODE=check; shift ;;
  --verify) MODE=verify; shift ;;
  --save-locks) MODE=save; shift ;;
  --no-locks) MODE=nolocks; shift ;;
esac
cd "$REPO"
python3 -I - "$MODE" "${1:-}" <<'PY'
import json, os, re, subprocess, sys
mode, tag = sys.argv[1], sys.argv[2]
LEZ = "logos-execution-zone.git"
table = json.load(open("networks/lez-protocols.json"))["protocols"]
buildable = [t for t in table if not t.endswith("-rc3")]

def tree_files():
    try:
        out = subprocess.run(["git", "ls-files", "-c", "--exclude-standard"], capture_output=True, text=True, check=True).stdout
        return out.split("\n")
    except (OSError, subprocess.CalledProcessError):  # a copied tree without .git (Colab tarball)
        found = []
        for root, dirs, names in os.walk("."):
            dirs[:] = [d for d in dirs if d not in (".git", "run", "target", "node_modules", "lib") and not d.startswith("target-")]
            found += [os.path.relpath(os.path.join(root, n)) for n in names]
        return found

skip = ("scripts/fixtures/", "colab/", "attest-spike/", "networks/locks/")
files = [f for f in tree_files() if f and not f.startswith(skip) and os.path.isfile(f)]
tomls = sorted(f for f in files if os.path.basename(f) == "Cargo.toml" and LEZ in open(f).read())
locks = sorted(f for f in files if os.path.basename(f) == "Cargo.lock" and LEZ in open(f).read())

def cli_tag():
    m = re.search(r'^lee = .*logos-execution-zone\.git", tag = "([^"]+)"', open("lez-bridge/cli/Cargo.toml").read(), re.M)
    return m.group(1) if m else None

def pinned(lock, t):
    return "networks/locks/%s.%s.Cargo.lock" % (os.path.dirname(lock).replace("/", "."), t)

def is_pinned(lock):
    return any(os.path.exists(pinned(lock, t)) for t in buildable)

if mode in ("verify", "save"):
    tag = tag or cli_tag()
if tag not in buildable:
    sys.exit("set-lez-version: %r is not a buildable release of networks/lez-protocols.json (%s)" % (tag, ", ".join(buildable)))
commit = table[tag]["commit"]

if mode == "save":
    # every LEZ source line of every lock must already be this tag's: the locks were resolved for it
    def off(text):
        return [m for m in re.findall(r"%s\?tag=([^#\")]+)(?:#([0-9a-f]{40}))?" % re.escape(LEZ), text) if m[0] != tag or m[1] not in ("", commit)]
    bad = [f for f in locks if off(open(f).read())]
    toml_bad = [f for f in tomls if re.search(r'%s", tag = "(?!%s")' % (re.escape(LEZ), re.escape(tag)), open(f).read())]
    if bad or toml_bad:
        sys.exit("set-lez-version --save-locks: not every Cargo file is on LEZ %s: %s" % (tag, ", ".join(toml_bad + bad)))
    for f in [f for f in locks if is_pinned(f)]:
        p = pinned(f, tag)
        new = open(f).read()
        if not os.path.exists(p) or open(p).read() != new:
            open(p, "w").write(new)
            print("saved " + p)
    print("pinned locks for LEZ %s: %s" % (tag, ", ".join(pinned(f, tag) for f in locks if is_pinned(f))))
    sys.exit(0)

new = {}  # path -> new content
problems = []
for f in tomls:
    new[f] = re.sub(r'(logos-execution-zone\.git", tag = ")[^"]+(")', r"\g<1>%s\g<2>" % tag, open(f).read())
for f in locks:
    p = pinned(f, tag)
    if mode == "nolocks" or not is_pinned(f):
        new[f] = re.sub(r"(logos-execution-zone\.git\?tag=)[^#\"]+#[0-9a-f]{40}", r"\g<1>%s#%s" % (tag, commit), open(f).read())
    elif os.path.exists(p):
        new[f] = open(p).read()
    else:
        problems.append("no pinned lock %s for %s (switch with --no-locks, resolve it, --save-locks)" % (p, f))
v = open("VERSIONS.toml").read()
ids = [k for k, t in re.findall(r'^\[lez\.([^\]]+)\]\ntag = \{ v = "([^"]+)"', v, re.M) if t == tag]
if not ids:
    problems.append("VERSIONS.toml has no [lez.<id>] with tag %s: add it (tag, commit, sources) first" % tag)
else:
    v2 = re.sub(r'^lez_build = "[^"]*"', 'lez_build = "%s"' % ids[0], v, flags=re.M)
    v2 = re.sub(r'^(kit_commit = \{ v = ")[0-9a-f]{40}(", src = "scripts/judge-demo.sh KIT_COMMIT \(LEZ )[^ ]+( release tag\)" \})',
                r"\g<1>%s\g<2>%s\g<3>" % (commit, tag), v2, flags=re.M)
    if not re.search(r'^lez_build = "%s"' % re.escape(ids[0]), v2, re.M) or commit not in v2:
        problems.append("VERSIONS.toml: lez_build or [judge_demo].kit_commit not found")
    new["VERSIONS.toml"] = v2
for f in ("scripts/e2e-ci.sh", "scripts/judge-demo.sh"):
    s, n = re.subn(r"KIT_COMMIT=\$\{KIT_COMMIT:-[0-9a-f]{40}\}", "KIT_COMMIT=${KIT_COMMIT:-%s}" % commit, open(f).read())
    if n != 1:
        problems.append("%s: no KIT_COMMIT default" % f)
    new[f] = s
f = ".github/workflows/e2e.yml"
if os.path.exists(f):
    new[f] = re.sub(r"KIT_COMMIT: [0-9a-f]{40}", "KIT_COMMIT: %s" % commit, open(f).read())
if problems:
    sys.exit("set-lez-version: nothing changed:\n  " + "\n  ".join(problems))

changed = [p for p, s in new.items() if open(p).read() != s]
if mode == "verify":
    if changed:
        sys.exit("set-lez-version --verify: the tree is not wholly on LEZ %s (lez-bridge/cli/Cargo.toml); these differ: %s\n"
                 "  run scripts/set-lez-version.sh %s (or the release you want), then build" % (tag, ", ".join(changed), tag))
    print("the tree is on LEZ %s (%s): %d Cargo.toml tags, %d locks (%d pinned), lez_build, kit commits" % (
        tag, commit[:8], len(tomls), len(locks), sum(map(is_pinned, locks))))
    sys.exit(0)
if mode in ("switch", "nolocks"):
    for p in changed:
        open(p, "w").write(new[p])
print(("would change" if mode == "check" else "changed") + " %d files for LEZ %s (%s)" % (len(changed), tag, commit[:8]))
for c in changed:
    print("  " + c)
if mode == "nolocks":
    print("the pinned locks got the LEZ source lines only: resolve them (cargo metadata, no --locked), check, then --save-locks")
PY
