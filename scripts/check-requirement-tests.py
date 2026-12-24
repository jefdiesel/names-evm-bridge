#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Check docs/rfp/TESTS.md, the test index for RFP-022 Reliability 11.

    python3 -I scripts/check-requirement-tests.py [--strict] [--root DIR]

RFP-022 Reliability 11: "Every hard requirement has at least one corresponding test." The index
`docs/rfp/TESTS.md` has one table per RFP (headings `## RFP-022` and `## RFP-021`) and one row per
hard requirement. This script, standard library only:

  1. reads the hard-requirement ids from `docs/REQUIREMENTS.md` (the tables under `## RFP-022` and
     `## RFP-021`; `Soft*` rows are not hard requirements; a range row such as `Sup3–5` stands for
     Sup3, Sup4 and Sup5);
  2. checks that each of those ids has exactly one row in TESTS.md, and that TESTS.md has no row
     for any other id;
  3. checks every test named in a row's tests column, written as a backticked `path::name` with a
     repository-relative path:
       - Rust (.rs): `fn name(` or `fn name<`, with `#[test]` or `#[tokio::test]` among the
         attribute lines just above it;
       - Solidity (.sol): `function name(`, where name starts with `test` or `invariant` (forge's
         test and invariant functions);
       - JavaScript (.mjs, .js, .cjs, .ts): `test("name"` or `it("name"` (any quote kind), with
         the exact title;
       - Python (.py): `def name(`, where name starts with `test`;
       - any file as `path::<script>`: a shell script, CI check or other script that asserts by
         itself; the file must exist.
     A name must match whole: a test renamed from `test_Foo` to `test_FooBar` no longer matches.
  4. prints the counts and every NO TEST row.

A row's tests column holds one or more tests, or `NO TEST`, or `descoped`, and nothing else.

Exit 1 on a missing row, a duplicate row, a row for an unknown id, a row with no tests and no
`NO TEST`/`descoped`, or a test that does not exist; with --strict, also on any NO TEST row.
Exit 0 otherwise (NO TEST rows are listed). Exit 2 on a usage error or an unreadable file.
"""

import argparse
import os
import re
import sys

RFPS = ("RFP-022", "RFP-021")
SECTION = re.compile(r"^##\s+(RFP-02[12])\s*$")
RANGE = re.compile(r"^([A-Za-z]+)(\d+)\s*[\u2013\u2014-]\s*(?:[A-Za-z]+)?(\d+)$")
SINGLE = re.compile(r"^[A-Za-z]+\d+$")
TICKED = re.compile(r"`([^`]*)`")
SCRIPT = "<script>"

JS_EXT = (".mjs", ".js", ".cjs", ".ts")


def read_text(path):
    try:
        with open(path, encoding="utf-8") as f:
            return f.read()
    except (OSError, UnicodeDecodeError) as e:
        print(f"error: cannot read {path}: {e}", file=sys.stderr)
        sys.exit(2)


def split_row(line):
    """Cells of a markdown table row; `|` inside backticks or escaped as `\\|` does not split."""
    spans = []

    def keep(m):
        spans.append(m.group(0))
        return f"\x00{len(spans) - 1}\x00"

    body = TICKED.sub(keep, line.strip())
    body = body.replace("\\|", "\x01")
    if body.startswith("|"):
        body = body[1:]
    if body.endswith("|"):
        body = body[:-1]
    cells = []
    for c in body.split("|"):
        c = re.sub(r"\x00(\d+)\x00", lambda m: spans[int(m.group(1))], c)
        cells.append(c.replace("\x01", "|").strip())
    return cells


def table_rows(text, path):
    """{rfp: [(line_no, cells)]} for the table rows under `## RFP-022` and `## RFP-021`."""
    rows = {r: [] for r in RFPS}
    seen = set()
    section = None
    for no, line in enumerate(text.splitlines(), 1):
        m = SECTION.match(line)
        if m:
            section = m.group(1)
            seen.add(section)
            continue
        if line.startswith("#"):
            section = None
            continue
        if section is None or not line.lstrip().startswith("|"):
            continue
        cells = split_row(line)
        if not cells or cells[0].strip("* ").lower() in ("id", "#"):
            continue
        if all(re.fullmatch(r":?-+:?", c) for c in cells if c):
            continue
        rows[section].append((no, cells))
    missing = [r for r in RFPS if r not in seen]
    if missing:
        print(f"error: {path} has no section heading `## {missing[0]}`", file=sys.stderr)
        sys.exit(2)
    return rows


def expand_id(raw):
    """`Sup3–5` -> [Sup3, Sup4, Sup5]; `F1` -> [F1]; anything else -> None."""
    raw = raw.strip("* ")
    if SINGLE.match(raw):
        return [raw]
    m = RANGE.match(raw)
    if m:
        prefix, lo, hi = m.group(1), int(m.group(2)), int(m.group(3))
        if lo < hi:
            return [f"{prefix}{n}" for n in range(lo, hi + 1)]
    return None


def hard_ids(req_text, req_path):
    """{rfp: [ids in order]} of hard requirements in docs/REQUIREMENTS.md."""
    out = {}
    for rfp, rows in table_rows(req_text, req_path).items():
        ids = []
        for no, cells in rows:
            raw = cells[0].strip("* ")
            if raw.startswith("Soft"):
                continue
            ex = expand_id(raw)
            if ex is None:
                print(f"error: {req_path}:{no}: cannot read the id {raw!r}", file=sys.stderr)
                sys.exit(2)
            ids.extend(ex)
        out[rfp] = ids
    return out


class Row:
    def __init__(self, rfp, rid, line, words, tests, state, problems):
        self.rfp, self.id, self.line, self.words = rfp, rid, line, words
        self.tests, self.state, self.problems = tests, state, problems


def index_rows(idx_text, idx_path):
    out = {r: [] for r in RFPS}
    for rfp, rows in table_rows(idx_text, idx_path).items():
        for no, cells in rows:
            rid = cells[0].strip("* ")
            words = cells[1] if len(cells) > 1 else ""
            col = cells[2] if len(cells) > 2 else ""
            tests, problems = [], []
            for span in TICKED.findall(col):
                if "::" in span:
                    path, name = span.split("::", 1)
                    tests.append((path.strip(), name.strip()))
                else:
                    problems.append(f"`{span}` in the tests column is not a `path::name`")
            rest = TICKED.sub(" ", col)
            no_test = re.search(r"\bNO TEST\b", rest) is not None
            descoped = re.search(r"\bdescoped\b", rest, re.IGNORECASE) is not None
            states = [s for s, on in (("tests", bool(tests)), ("NO TEST", no_test), ("descoped", descoped)) if on]
            if len(states) > 1:
                problems.append("the tests column mixes " + " and ".join(states))
                state = None
            elif not states:
                problems.append("the tests column has no test, `NO TEST` or `descoped`")
                state = None
            else:
                state = states[0]
            out[rfp].append(Row(rfp, rid, no, words, tests, state, problems))
    return out


def attrs_above(lines, i):
    """The attribute and comment lines directly above line index i."""
    block = []
    j = i - 1
    while j >= 0:
        s = lines[j].strip()
        if s.startswith(("#[", "//", "/*", "*")):
            block.append(s)
            j -= 1
            continue
        if s.endswith("]"):
            # the last line of an attribute written over several lines: go up to its `#[`
            k = j
            while k >= 0 and j - k < 12 and not lines[k].strip().startswith("#["):
                k -= 1
            if k < 0 or not lines[k].strip().startswith("#["):
                break
            block.extend(l.strip() for l in lines[k:j + 1])
            j = k - 1
            continue
        break
    return block


def find_test(root, path, name):
    """None if `path::name` is a test definition, else the reason it is not."""
    if not path or os.path.isabs(path) or ".." in path.replace("\\", "/").split("/"):
        return f"{path!r} is not a repository-relative path"
    full = os.path.join(root, path)
    if not os.path.isfile(full):
        return f"no file {path}"
    if name == SCRIPT:
        return None
    if not name:
        return "empty test name"
    try:
        with open(full, encoding="utf-8") as f:
            text = f.read()
    except (OSError, UnicodeDecodeError) as e:
        return f"cannot read {path}: {e}"
    n = re.escape(name)
    if path.endswith(".rs"):
        lines = text.splitlines()
        pat = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+" + n + r"\s*[(<]")
        found = False
        for i, l in enumerate(lines):
            if pat.match(l):
                found = True
                if any(re.match(r"#\[(?:tokio::)?test\b", a) for a in attrs_above(lines, i)):
                    return None
        return f"`fn {name}` in {path} has no #[test]" if found else f"no `fn {name}` in {path}"
    if path.endswith(".sol"):
        if not re.match(r"^(test|invariant)", name):
            return f"{name} is not a forge test or invariant function (test*/invariant*)"
        if re.search(r"^\s*function\s+" + n + r"\s*\(", text, re.M):
            return None
        return f"no `function {name}(` in {path}"
    if path.endswith(JS_EXT):
        pat = r"""\b(?:test|it)(?:\.only|\.skip|\.todo)?\s*\(\s*(["'`])""" + n + r"\1"
        if re.search(pat, text):
            return None
        return f'no test("{name}") or it("{name}") in {path}'
    if path.endswith(".py"):
        if not name.startswith("test"):
            return f"{name} is not a Python test (test*)"
        if re.search(r"^\s*(?:async\s+)?def\s+" + n + r"\s*\(", text, re.M):
            return None
        return f"no `def {name}(` in {path}"
    return f"{path}: no test form for this file type (cite a script as {path}::{SCRIPT})"


def main(argv=None):
    here = os.path.dirname(os.path.abspath(__file__))
    ap = argparse.ArgumentParser(description="Check docs/rfp/TESTS.md against docs/REQUIREMENTS.md.")
    ap.add_argument("--strict", action="store_true", help="also fail on any NO TEST row")
    ap.add_argument("--root", default=os.path.dirname(here), help="repository root (default: the parent of scripts/)")
    ap.add_argument("--requirements", default="docs/REQUIREMENTS.md", help="relative to the root")
    ap.add_argument("--tests", default="docs/rfp/TESTS.md", help="relative to the root")
    a = ap.parse_args(argv)

    req_path = os.path.join(a.root, a.requirements)
    idx_path = os.path.join(a.root, a.tests)
    want = hard_ids(read_text(req_path), a.requirements)
    have = index_rows(read_text(idx_path), a.tests)

    errors, warnings = [], []
    totals = {"tests": 0, "NO TEST": 0, "descoped": 0}
    refs = 0
    no_test_rows = []
    summary = []
    for rfp in RFPS:
        rows = have[rfp]
        by_id = {}
        for r in rows:
            if r.id in by_id:
                errors.append(f"{rfp} {r.id}: duplicate row ({a.tests}:{by_id[r.id].line} and :{r.line})")
                continue
            by_id[r.id] = r
        wanted = set(want[rfp])
        for rid in want[rfp]:
            if rid not in by_id:
                errors.append(f"{rfp} {rid}: hard requirement in {a.requirements} has no row in {a.tests}")
        for r in rows:
            if r.id not in wanted:
                errors.append(f"{rfp} {r.id}: row in {a.tests}:{r.line} is not a hard requirement in {a.requirements}")
        order = [r.id for r in rows if r.id in wanted]
        if order != [i for i in want[rfp] if i in by_id]:
            warnings.append(f"{rfp}: rows are not in {a.requirements}'s order")
        counts = {"tests": 0, "NO TEST": 0, "descoped": 0}
        for r in by_id.values():
            for p in r.problems:
                errors.append(f"{rfp} {r.id}: {p} ({a.tests}:{r.line})")
            if r.state is None:
                continue
            counts[r.state] += 1
            if r.state == "NO TEST":
                no_test_rows.append(r)
            for path, name in r.tests:
                refs += 1
                why = find_test(a.root, path, name)
                if why:
                    errors.append(f"{rfp} {r.id}: `{path}::{name}`: {why}")
        for k in totals:
            totals[k] += counts[k]
        summary.append(f"{rfp}: {len(by_id)} rows for {len(want[rfp])} hard requirements: "
                       f"{counts['tests']} with a test, {counts['NO TEST']} NO TEST, {counts['descoped']} descoped")

    for s in summary:
        print(s)
    nrows = sum(totals.values())
    print(f"Total: {nrows} rows: {totals['tests']} with a test, {totals['NO TEST']} NO TEST, "
          f"{totals['descoped']} descoped; {refs} test references checked")
    if no_test_rows:
        print(f"NO TEST rows ({len(no_test_rows)}):")
        for r in no_test_rows:
            print(f"  {r.rfp} {r.id}: {r.words}")
    for w in warnings:
        print(f"warning: {w}")
    for e in errors:
        print(f"ERROR {e}")
    if errors:
        print(f"FAIL: {len(errors)} error(s)")
        return 1
    if a.strict and no_test_rows:
        print(f"FAIL (--strict): {len(no_test_rows)} NO TEST row(s)")
        return 1
    print("OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
