#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests of the documentation requirements of RFP-022 and RFP-021 (stdlib unittest, offline).

    PYTHONDONTWRITEBYTECODE=1 python3 -I scripts/test_docs.py [-v]

RFP-022 Reliability 11 asks for a test of every hard requirement, the documentation requirements
included. Each test here reads a document and checks it against the code or against the RFP's own
list, not only for a heading:

- the CLI's subcommands are read from its clap enums (`lez-bridge/cli/src/main.rs`, `attest.rs`)
  and the follower's from `lez-bridge/attest/follower/src/main.rs`;
- settings and their defaults are read from the serde structs and constants that define them;
- the typed error codes are read from `Code::ALL`, the module calls from the `.lidl` files and the
  consumer queries from the attestation program's IDL;
- cap values are read from every deploy script under `vault/script/`;
- each point an RFP lists for a document is first found in the RFP text (`upstream/`), then in the
  document by its anchor text.

Each row's check is a function `problems_*` that returns a list of problems. A test asserts that the
list is empty for the files in the tree, and that a copy of the document with one required item
taken out gives a problem, so the check would catch the gap it is for. The test names follow
`test_<rfp>_<id>_<what>`; `docs/rfp/TESTS.md` cites them.

What a test cannot decide from the repository is said in its docstring (the decision log's currency,
the cost of a committee attack in ETH).
"""

import json
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

USERS = "docs/rfp/USERS.md"
OPERATORS = "docs/rfp/OPERATORS.md"
DEPLOYERS = "docs/rfp/DEPLOYERS.md"
TRUST = "docs/rfp/SECURITY-AND-TRUST.md"
SPEC = "docs/rfp/LIGHT-CLIENT-SPEC.md"
OPERATOR_MODULE = "docs/OPERATOR.md"
DECISIONS = "docs/DECISIONS.md"
DESIGN = "DESIGN.md"
FOLLOWER_README = "lez-bridge/attest/follower/README.md"
RFP022 = "upstream/RFP-022-wrapped-erc20.md"
RFP021 = "upstream/RFP-021-ethereum-state-attestation.md"

CLI_MAIN = "lez-bridge/cli/src/main.rs"
CLI_ATTEST = "lez-bridge/cli/src/attest.rs"
CLI_SRC = "lez-bridge/cli/src"
CODES = "lez-bridge/attest/core/src/codes.rs"
ATTEST_CORE = "lez-bridge/attest/core/src/lib.rs"
ATTEST_IDL = "lez-bridge/attest/artifacts/eth_attest-idl.json"
FOLLOWER_CONFIG = "lez-bridge/attest/follower/src/config.rs"
FOLLOWER_MAIN = "lez-bridge/attest/follower/src/main.rs"
FOLLOWER_PLAN = "lez-bridge/attest/follower/src/plan.rs"
LC_LIDL = "modules/lez_light_client/rust-lib/lez_light_client.lidl"
LC_JOB = "modules/lez_light_client/rust-lib/src/job.rs"
OP_LIDL = "modules/lez_bridge_operator/rust-lib/lez_bridge_operator.lidl"
OP_CONFIG = "modules/lez_bridge_operator/rust-lib/src/config.rs"
OP_RELAY_CORE = "modules/lez_bridge_operator/rust-lib/src/relay/core.rs"
VAULT = "vault/src/BridgeVault.sol"
VAULT_SCRIPTS = "vault/script"
BRIDGE_PROGRAM = "lez-bridge/bridge/src/lib.rs"
DEPLOY_SH = "deploy/deploy.sh"


def read(rel):
    return (ROOT / rel).read_text(encoding="utf-8")


# Inputs the public export (scripts/export-public.sh) holds back: the RFP copies in upstream/. A test that needs one
# skips, saying so, in a copy that lacks it, and runs in full where it is (this repository and its CI).
def needs_held_back(*rels):
    missing = [r for r in rels if not (ROOT / r).exists()]
    return unittest.skipIf(bool(missing), f"not in this copy (the public export holds back {', '.join(missing)})")


def drop(text, pattern, count=0):
    """`text` with every match of `pattern` removed (the mutation the self-checks make)."""
    out, n = re.subn(pattern, "", text, count=count)
    if n == 0:
        raise AssertionError(f"mutation found nothing to remove: {pattern!r}")
    return out


# ---------------------------------------------------------------------------------------------
# Markdown


FENCE = re.compile(r"^[ \t]*```.*?^[ \t]*```[ \t]*$", re.M | re.S)
HEADING = re.compile(r"^(#{1,6})[ \t]+(.+?)[ \t]*$", re.M)


def headings(text):
    """(level, title, start, end of line) of every heading outside fenced code."""
    fenced = [(m.start(), m.end()) for m in FENCE.finditer(text)]
    out = []
    for m in HEADING.finditer(text):
        if any(a <= m.start() < b for a, b in fenced):
            continue
        out.append((len(m.group(1)), m.group(2), m.start(), m.end()))
    return out


def section(text, title):
    """The section whose heading matches the regex `title`, up to the next heading of its level or
    higher; None if there is none."""
    hs = headings(text)
    for i, (level, t, start, _) in enumerate(hs):
        if re.search(title, t):
            for level2, _, start2, _ in hs[i + 1:]:
                if level2 <= level:
                    return text[start:start2]
            return text[start:]
    return None


def split_cells(line):
    """Cells of a markdown table row; `|` inside backticks or escaped does not split."""
    cells, cur, tick = [], [], False
    s = line.strip()
    i = 0
    while i < len(s):
        c = s[i]
        if c == "\\" and i + 1 < len(s) and s[i + 1] == "|":
            cur.append("|")
            i += 2
            continue
        if c == "`":
            tick = not tick
        if c == "|" and not tick:
            cells.append("".join(cur))
            cur = []
        else:
            cur.append(c)
        i += 1
    cells.append("".join(cur))
    if cells and not cells[0].strip():
        cells = cells[1:]
    if cells and not cells[-1].strip():
        cells = cells[:-1]
    return [c.strip() for c in cells]


def table_rows(text):
    """Body rows of every markdown table in `text` (header and separator rows dropped)."""
    rows, prev_table = [], False
    for line in text.splitlines():
        if not line.lstrip().startswith("|"):
            prev_table = False
            continue
        cells = split_cells(line)
        if all(re.fullmatch(r":?-{3,}:?", c) for c in cells if c):
            if rows and prev_table:
                rows.pop()  # the line above was the header
            prev_table = True
            continue
        rows.append(cells)
        prev_table = True
    return rows


def code_spans(text):
    """Inline code spans and the lines of fenced blocks (a shell comment `  # …` cut off), each
    with whitespace runs made single spaces."""
    spans = []
    for m in FENCE.finditer(text):
        for line in m.group(0).splitlines()[1:-1]:
            spans.append(re.sub(r"\s+#\s.*$", "", line))
    rest = FENCE.sub("", text)
    spans.extend(m.group(1) for m in re.finditer(r"`([^`]+)`", rest))
    return [re.sub(r"\s+", " ", s).strip() for s in spans]


def tokens(span):
    """Words of a code span, with brackets and trailing punctuation taken off."""
    out = []
    for t in span.split(" "):
        t = t.strip("[](){},;")
        if t:
            out.append(t)
    return out


def links(text):
    """Targets of the markdown links in `text`."""
    return re.findall(r"\]\(([^)\s]+)\)", text)


def names_path(doc_text, doc_rel, target_rel):
    """Whether `doc_text` (at `doc_rel`) names `target_rel`, as a link or as a code span."""
    base = (ROOT / doc_rel).parent
    for t in links(doc_text):
        if (base / t.split("#")[0]).resolve() == (ROOT / target_rel).resolve():
            return True
    return f"`{target_rel}`" in doc_text


# ---------------------------------------------------------------------------------------------
# Rust


def _clean(line):
    """A source line with comments and string and char literals removed, for bracket counting."""
    out, i, in_str = [], 0, False
    while i < len(line):
        c = line[i]
        if in_str:
            if c == "\\":
                i += 2
                continue
            if c == '"':
                in_str = False
            i += 1
            continue
        if c == '"':
            in_str = True
            i += 1
            continue
        if line.startswith("//", i):
            break
        m = re.match(r"'(?:\\.|[^\\'])'", line[i:])
        if m:
            i += len(m.group(0))
            continue
        out.append(c)
        i += 1
    return "".join(out)


def _depth(line):
    c = _clean(line)
    return sum(ch in "{[(" for ch in c) - sum(ch in "}])" for ch in c)


def body_lines(src, header):
    """The lines strictly inside the `{ … }` that the regex `header` ends at."""
    m = re.search(header, src)
    if not m:
        raise AssertionError(f"not found in source: {header!r}")
    depth, out = 1, []
    for line in src[m.end():].split("\n"):
        d = depth
        for ch in _clean(line):
            if ch in "{[(":
                d += 1
            elif ch in "}])":
                d -= 1
                if d == 0:
                    return out
        out.append(line)
        depth = d
    raise AssertionError(f"unbalanced body after {header!r}")


def items(lines):
    """Top-level items of a struct or enum body: {head, docs, attrs, text}."""
    res, docs, attrs, depth, cur, mode = [], [], [], 0, None, None
    for line in lines:
        s = line.strip()
        start = depth
        depth += _depth(line)
        if start == 0:
            if s.startswith("///"):
                docs.append(s[3:].strip())
                continue
            if not s or s.startswith("//"):
                continue
            if s.startswith("#["):
                attrs.append(s)
                mode = "attr" if depth > 0 else None
                continue
            cur = {"head": s, "docs": docs, "attrs": attrs, "text": [line]}
            res.append(cur)
            docs, attrs = [], []
            mode = "item" if depth > 0 else None
        else:
            if mode == "attr":
                attrs[-1] += " " + s
            elif mode == "item":
                cur["text"].append(line)
            if depth == 0:
                mode = None
    return res


FIELD = re.compile(r"^(?:pub(?:\([^)]*\))?\s+)?(\w+)\s*:\s*(.+?),?$")


def struct_fields(src, name):
    """[(field, type, attrs text, docs)] of `struct name { … }`."""
    out = []
    for it in items(body_lines(src, r"\bstruct\s+" + re.escape(name) + r"\b[^{;]*\{")):
        m = FIELD.match(it["head"])
        if m:
            out.append((m.group(1), m.group(2), " ".join(it["attrs"]), " ".join(it["docs"])))
    return out


def enum_variants(src, name):
    """[{name, docs, attrs, fields, tuple}] of `enum name { … }`."""
    out = []
    for it in items(body_lines(src, r"\benum\s+" + re.escape(name) + r"\b[^{;]*\{")):
        m = re.match(r"([A-Z]\w*)\s*(\{|\(|,|$)", it["head"])
        if not m:
            continue
        v = {"name": m.group(1), "docs": " ".join(it["docs"]), "attrs": " ".join(it["attrs"]), "fields": [], "tuple": None}
        if m.group(2) == "{":
            for f in items(it["text"][1:-1]):
                fm = FIELD.match(f["head"])
                if fm:
                    v["fields"].append((fm.group(1), fm.group(2), " ".join(f["attrs"]), " ".join(f["docs"])))
        elif m.group(2) == "(":
            v["tuple"] = re.match(r"[A-Z]\w*\s*\(([^)]*)\)", it["head"]).group(1).strip()
        out.append(v)
    return out


def kebab(name):
    return re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower()


def rust_literal(expr):
    """The value of a default function's body: an integer, a string, a bool or a list of strings."""
    e = expr.strip().rstrip(";").strip()
    if re.fullmatch(r"[0-9_]+", e):
        return int(e.replace("_", ""))
    if e in ("true", "false"):
        return e == "true"
    m = re.fullmatch(r'"([^"]*)"\.(?:into|to_string|to_owned)\(\)', e)
    if m:
        return m.group(1)
    m = re.fullmatch(r"vec!\[(.*)\]", e, re.S)
    if m:
        return re.findall(r'"([^"]*)"', m.group(1))
    raise AssertionError(f"cannot read the default {expr!r}")


def serde_defaults(src, struct):
    """{field: default} of a serde struct: a `default = "f"` function's value, `None` for a bare
    `default` (none, empty or false) and for a required field (key absent from the result)."""
    out = {}
    for name, typ, attrs, _ in struct_fields(src, struct):
        m = re.search(r'default\s*=\s*"(\w+)"', attrs)
        if m:
            fm = re.search(r"\bfn\s+" + m.group(1) + r"\s*\(\)\s*->\s*[^{]+\{(.*?)\n?\}", src, re.S)
            if not fm:
                raise AssertionError(f"no fn {m.group(1)} for {struct}.{name}")
            body = re.sub(r"^\s*//.*$", "", fm.group(1), flags=re.M)
            out[name] = rust_literal(body)
        elif re.search(r"\bdefault\b", attrs):
            out[name] = None
    return out


def rust_const(src, name):
    m = re.search(r"\bconst\s+" + re.escape(name) + r"\s*:\s*[^=]+=\s*([^;]+);", src)
    if not m:
        raise AssertionError(f"no const {name}")
    e = m.group(1).strip()
    if re.fullmatch(r"[0-9_]+(?:\.[0-9]+)?", e):
        return float(e) if "." in e else int(e.replace("_", ""))
    m2 = re.fullmatch(r"([0-9_]+)\s*\*\s*([0-9_]+)", e)
    if m2:
        return int(m2.group(1).replace("_", "")) * int(m2.group(2).replace("_", ""))
    return e


def lidl(rel):
    """(methods, events) of a .lidl module interface."""
    t = read(rel)
    return re.findall(r"^\s*method\s+(\w+)\(", t, re.M), re.findall(r"^\s*event\s+(\w+)\(", t, re.M)


# ---------------------------------------------------------------------------------------------
# The lez-bridge CLI, from its clap enums


class Cli:
    def __init__(self):
        self.srcs = "\n".join(p.read_text(encoding="utf-8") for p in sorted((ROOT / CLI_SRC).glob("*.rs")))
        main_src, att_src = read(CLI_MAIN), read(CLI_ATTEST)
        self.top = {}  # top-level flag -> takes a value
        for name, typ, attrs, _ in struct_fields(main_src, "Cli"):
            if "arg(" in attrs and re.search(r"\blong\b", attrs):
                self.top["--" + name.replace("_", "-")] = typ.strip() != "bool"
        self.globals = {f for f, _ in self.top.items()} & {
            "--" + n.replace("_", "-") for n, _, a, _ in struct_fields(main_src, "Cli") if "global = true" in a}
        self.main = {kebab(v["name"]): v for v in enum_variants(main_src, "Command")}
        self.attest = {kebab(v["name"]): v for v in enum_variants(att_src, "AttestCommand")}

    def flags(self, v):
        """Every `--flag` a variant accepts (its own, flattened, and the global ones)."""
        out = set(self.globals)
        fields = list(v["fields"])
        if v["tuple"]:
            fields = struct_fields(self.srcs, v["tuple"].split("::")[-1])
        stack = fields
        while stack:
            name, typ, attrs, _ = stack.pop()
            if "command(flatten)" in attrs:
                t = re.sub(r"^Option<(.*)>$", r"\1", typ.strip()).split("::")[-1]
                stack.extend(struct_fields(self.srcs, t))
                continue
            if "command(subcommand)" in attrs or "arg(" not in attrs:
                continue
            m = re.search(r'long\s*=\s*"([^"]+)"', attrs)
            if m:
                out.add("--" + m.group(1))
            elif re.search(r"\blong\b", attrs):
                out.add("--" + name.replace("_", "-"))
        return out

    def invocations(self, text):
        """(level, subcommand, flags, span) for every `lez-bridge …` in a code span, and for every
        span that starts with a subcommand's name (`claim --relay`, `attest show`)."""
        out = []
        for span in code_spans(text):
            tk = tokens(span)
            starts = [i + 1 for i, t in enumerate(tk) if t == "lez-bridge" or t.endswith("/lez-bridge")]
            if not starts and tk and (tk[0] in self.main or tk[0] == "attest"):
                starts = [0]
            for i in starts:
                while i < len(tk) and tk[i].startswith("--"):
                    f = tk[i].split("=")[0]
                    i += 2 if self.top.get(f) and "=" not in tk[i] else 1
                if i >= len(tk) or tk[i] not in self.main:
                    if i < len(tk) and re.fullmatch(r"[a-z][a-z0-9-]*", tk[i]):
                        out.append(("unknown", tk[i], set(), span))
                    continue
                sub, j = tk[i], i + 1
                level, var = "main", self.main[sub]
                if sub == "attest" and j < len(tk) and tk[j] in self.attest:
                    level, sub, var, j = "attest", tk[j], self.attest[tk[j]], j + 1
                end = next((k for k in range(j, len(tk)) if tk[k] in ("lez-bridge", "&&", "|", ";")), len(tk))
                flags = {t.split("=")[0] for t in tk[j:end] if t.startswith("--") and t != "--help"}
                out.append((level, sub, flags, span))
        return out


# ---------------------------------------------------------------------------------------------
# RFP-022 R13 / RFP-021 Sup5: the CLI


# Hidden subcommands no user or operator runs (the test checks each is `hide = true` and says so).
TEST_ONLY_COMMANDS = {"raw-call"}


def cli_doc_set():
    """The CLI's user and operator documents: USERS.md, OPERATORS.md and DEPLOYERS.md (a deployer
    operates its own deployment), and docs/OPERATOR.md, which OPERATORS.md names."""
    docs = {USERS: read(USERS), OPERATORS: read(OPERATORS), DEPLOYERS: read(DEPLOYERS)}
    if names_path(docs[OPERATORS], OPERATORS, OPERATOR_MODULE):
        docs[OPERATOR_MODULE] = read(OPERATOR_MODULE)
    return docs


def problems_cli_documented(cli, docs, level):
    probs = []
    known = cli.main if level == "main" else cli.attest
    for name in TEST_ONLY_COMMANDS:
        v = cli.main.get(name)
        if v is None or "hide = true" not in v["attrs"] or not v["docs"].startswith("Tests only"):
            probs.append(f"`{name}` is listed as test-only but is not a hidden `Tests only` subcommand")
    named = set()
    for text in docs.values():
        for lv, s, _, _ in cli.invocations(text):
            if lv == level:
                named.add(s)
            if level == "main" and lv == "attest":
                named.add("attest")  # `lez-bridge attest <sub>` names the parent too
    for name in known:
        if level == "main" and name in TEST_ONLY_COMMANDS:
            continue
        if name not in named:
            probs.append(f"{'lez-bridge' if level == 'main' else 'lez-bridge attest'} {name} is named in none of {sorted(docs)}")
    return probs


def paragraphs(text):
    """Paragraphs and list items of a markdown text (fenced blocks kept whole)."""
    out, cur, fence = [], [], False
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("```"):
            fence = not fence
        starts_item = not fence and re.match(r"(?:[-*]|\d+\.)\s", s)
        if not fence and (not s or starts_item) and cur:
            out.append("\n".join(cur))
            cur = []
        if s or fence:
            cur.append(line)
    if cur:
        out.append("\n".join(cur))
    return out


def problems_cli_flags(cli, text, doc):
    """Every `--flag` a document shows on a `lez-bridge` command exists on that command, except in
    a paragraph that says its command is on another branch (`not on `main``)."""
    probs = []
    for para in paragraphs(text):
        if re.search(r"not\s+on\s+`main`", para):
            continue
        for level, sub, flags, span in cli.invocations(para):
            if level == "unknown":
                probs.append(f"{doc}: `{span}`: lez-bridge has no subcommand {sub}")
                continue
            var = (cli.main if level == "main" else cli.attest)[sub]
            for f in sorted(flags - cli.flags(var)):
                probs.append(f"{doc}: `{span}`: {sub} has no {f}")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-022 R13: the operator module's jobs


def operator_jobs():
    src = read(OP_CONFIG)
    consts = dict(re.findall(r'pub const (JOB_\w+): &str = "(\w+)";', src))
    known = [consts[c] for c in re.search(r"KNOWN_JOBS: \[&str; \d+\] = \[([^\]]*)\]", src).group(1).replace(" ", "").split(",")]
    with_settings = {consts[c] for c in re.findall(r"\bname == (JOB_\w+)", src)}
    return known, with_settings


def job_fields(job):
    """The config keys one job takes besides `interval_s` and `autostart`, from config.rs."""
    src = read(OP_CONFIG)
    def flagged(fn):
        body = re.search(r"fn " + fn + r"\(&self\) -> bool \{(.*?)\n    \}", src, re.S).group(1)
        return re.findall(r"self\.(\w+)\.is_some\(\)", body)
    if job == "outbound_watch":
        return flagged("has_watch_fields")
    if job == "outbound_prep":
        watch_only = flagged("has_watch_only_fields")
        return [f for f in flagged("has_watch_fields") if f not in watch_only] + flagged("has_prep_only_fields")
    if job == "claim_relay":
        return ["relay." + n for n, _, _, _ in struct_fields(src, "RelayConfig")]
    raise AssertionError(job)


def problems_operator_jobs(operators_text, module_text):
    probs = []
    if not names_path(operators_text, OPERATORS, OPERATOR_MODULE):
        probs.append(f"{OPERATORS} does not name {OPERATOR_MODULE}, the operator module's journey")
    known, with_settings = operator_jobs()
    src = read(OP_CONFIG)
    for job in known:
        if not re.search(r"\b" + job + r"\b", module_text):
            probs.append(f"job {job} is not named in {OPERATOR_MODULE}")
    for job in sorted(with_settings):
        sec = section(module_text, r"^`?" + job + r"`?\b")
        if sec is None:
            probs.append(f"job {job} has no section in {OPERATOR_MODULE}")
            continue
        for key in job_fields(job) + ["interval_s"]:
            bare = key.split(".")[-1]
            if f"`{key}`" not in sec and not re.search(r"`(?:relay\.)?" + re.escape(bare) + r"`", sec):
                probs.append(f"{job}: setting `{key}` is not in its section")
        const = {"outbound_watch": "WATCH", "outbound_prep": "PREP", "claim_relay": "RELAY"}[job]
        default, minimum = rust_const(src, f"DEFAULT_{const}_INTERVAL_S"), rust_const(src, f"MIN_{const}_INTERVAL_S")
        rows = [r for r in table_rows(sec) if r and re.search(r"`interval_s`", r[0])]
        stated = " ".join(r[1] for r in rows if len(r) > 1)
        if not re.search(rf"default {default}\b", stated) or not re.search(rf"at least {minimum}\b", stated):
            probs.append(f"{job}: interval_s should read default {default}, at least {minimum}; the doc says {stated!r}")
    watch = section(module_text, r"^`?outbound_watch`?\b") or ""
    for key, const in (("page_hours", "DEFAULT_PAGE_HOURS"), ("stale_hours", "DEFAULT_STALE_HOURS"), ("lookback_blocks", "DEFAULT_LOOKBACK_BLOCKS")):
        want = rust_const(src, const)
        want = int(want) if float(want).is_integer() else want
        row = " ".join(r[1] for r in table_rows(watch) if r and f"`{key}`" in r[0] and len(r) > 1)
        if not re.search(rf"default {want:,}\b|default {want}\b", row):
            probs.append(f"outbound_watch: {key} default {want} is not what the doc says ({row!r})")
    prep = section(module_text, r"^`?outbound_prep`?\b") or ""
    row = " ".join(r[1] for r in table_rows(prep) if r and "`step_timeout_s`" in r[0] and len(r) > 1)
    for const in ("DEFAULT_STEP_TIMEOUT_S", "MIN_STEP_TIMEOUT_S", "MAX_STEP_TIMEOUT_S"):
        if not re.search(rf"\b{rust_const(src, const)}\b", row):
            probs.append(f"outbound_prep: step_timeout_s {const} {rust_const(src, const)} is not in the doc ({row!r})")
    # claim_relay: every default the module's relay settings fill in equals the doc's table
    relay = section(module_text, r"^`?claim_relay`?\b") or ""
    body = re.search(r"pub fn new\(payer: &str, bridge: &str\) -> Self \{\s*Self \{(.*?)\n\s*\}\s*\n\s*\}", read(OP_RELAY_CORE), re.S).group(1)
    defaults = {k: v.replace("_", "") for k, v in re.findall(r"(\w+):\s*([0-9_]+|true|false),", body)}
    checked = 0
    for r in table_rows(relay):
        if len(r) < 2:
            continue
        keys = [k.split(".")[-1] for k in re.findall(r"`([\w.]+)`", r[0])]
        vals = [v.strip() for v in r[1].split(":")[0].split(",")]
        if len(keys) < 2 or len(vals) != len(keys):
            continue
        for k, v in zip(keys, vals):
            if k in defaults:
                checked += 1
                if v.split(" ")[0] != defaults[k]:
                    probs.append(f"claim_relay: relay.{k} default is {defaults[k]} in the module, the doc says {v!r}")
    if checked < 10:
        probs.append(f"claim_relay: only {checked} relay defaults found in the doc's table")
    methods, events = lidl(OP_LIDL)
    for m in methods + events:
        if not re.search(r"\b" + m + r"\b", module_text):
            probs.append(f"lez_bridge_operator.{m} is not in {OPERATOR_MODULE}")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-022 R14: the deployer journey


def rfp_item(text, heading, number):
    """The text of item `number` of a numbered list under the `#### heading` of an RFP."""
    sec = section(text, r"^\+?\s*" + heading + r"$")
    if sec is None:
        raise AssertionError(f"no section {heading}")
    m = re.search(rf"^0?{number}\.\s(.*?)(?=^\d+\.\s|\Z)", sec, re.M | re.S)
    if not m:
        raise AssertionError(f"no item {number} under {heading}")
    return re.sub(r"\s+", " ", m.group(1)).strip()


# RFP-022 R14's own list, each with the section of DEPLOYERS.md that covers it and what it must hold.
R14_STEPS = [
    ("registering tokens", r"^2\. Steps", [r"`registerToken\(", r"`?lez-bridge (?:create-wrapped|register)\b|`register`"]),
    ("setting fees", r"^6\. Fees", [r"\*\*Denomination:\*\*", r"\*\*Rate:\*\*", r"\*\*Collection point:\*\*", r"\*\*Routing:\*\*"]),
    ("configuring the admin and freeze authorities", r"^2\. Steps", [r"--admin", r"--freezer", r"Action\.SetFreezer", r"Action\.ProposeAdmin", r"`acceptAdmin`"]),
    ("the finality depth", r"^8\. Finality depth", [r"\*\*Inbound:\*\*", r"\*\*Outbound:\*\*", r"L1_FINALITY_BOUND_SECONDS"]),
]


def problems_deployer_steps(rfp_text, doc):
    probs = []
    r14 = rfp_item(rfp_text, "Reliability", 14)
    for words, where, anchors in R14_STEPS:
        if words not in r14:
            probs.append(f"R14 no longer lists {words!r}: update R14_STEPS")
        sec = section(doc, where)
        if sec is None:
            probs.append(f"{DEPLOYERS}: no section {where!r} for {words!r}")
            continue
        for a in anchors:
            if not re.search(a, sec):
                probs.append(f"{DEPLOYERS}: {where!r} lacks {a!r} ({words})")
    return probs


def sol_declares(src, name):
    return bool(
        re.search(r"\b(?:function|event|error|enum|struct)\s+" + re.escape(name) + r"\b", src)
        or re.search(r"\bpublic\b[^;=(]*\b" + re.escape(name) + r"\s*[;=]", src)
        or re.search(r"[(,]\s*[\w\[\]]+(?:\s+(?:memory|calldata|storage))?\s+" + re.escape(name) + r"\s*[,)]", src))


def deploy_routes():
    """deploy.sh's ROUTE values and phases, and every forge script it runs or prints."""
    sh = read(DEPLOY_SH)
    routes = re.search(r"case \$ROUTE in ([\w|-]+)\)", sh).group(1).split("|")
    phases = re.search(r"\n\s*(preflight\|[\w|]+)\) PHASE=", sh).group(1).split("|")
    phases = [p for p in phases if p != "all"]
    scripts = sorted(set(re.findall(r"script/(\w+\.s\.sol)", sh)))
    return routes, phases, scripts


# Vault calls the deployed v4–v7 vaults had and the vault in this tree replaced with its timelock
# (commit ee5742c2). DEPLOYERS.md may name them only in a paragraph about v4–v7.
OLDER_VAULT_CALLS = {"setFreezer", "proposeAdmin"}


def problems_deployer_commands(cli, doc):
    probs = problems_cli_flags(cli, doc, DEPLOYERS)
    vault = read(VAULT)
    actions = set(re.findall(r"^\s*(\w+),?\s*//", "\n".join(body_lines(vault, r"\benum Action\s*\{")), re.M))
    if len(actions) < 10:
        probs.append(f"read only {sorted(actions)} from the vault's enum Action")
    for name in OLDER_VAULT_CALLS:
        if sol_declares(vault, name):
            probs.append(f"{VAULT} declares {name} again: take it out of OLDER_VAULT_CALLS")
    for para in paragraphs(doc):
        older = "v4–v7" in para
        # a call may also be a function of a forge script the same paragraph names (`run()`, `configure()`)
        scripts = "\n".join(read(f"{VAULT_SCRIPTS}/{n}") for n in sorted(set(re.findall(r"(\w+\.s\.sol)", para)))
                             if (ROOT / VAULT_SCRIPTS / n).is_file())
        for span in code_spans(para):
            m = re.fullmatch(r"([a-z][a-z0-9]*[A-Z]\w*|[a-z]\w*(?=\())(\(.*\))?", span)
            if not m or m.group(1).startswith("test"):
                continue
            if m.group(1) in OLDER_VAULT_CALLS:
                if not older:
                    probs.append(f"{DEPLOYERS}: `{span}` is a v4–v7 vault call, named outside a v4–v7 paragraph")
            elif not sol_declares(vault, m.group(1)) and not sol_declares(scripts, m.group(1)):
                probs.append(f"{DEPLOYERS}: `{span}`: neither {VAULT} nor a script named beside it declares {m.group(1)}")
        for a in re.findall(r"\bAction\.(\w+)", para):
            if a not in actions:
                probs.append(f"{DEPLOYERS}: Action.{a} is not in the vault's enum Action")
    for rel in sorted(set(re.findall(r"vault/script/\w+\.s\.sol", doc))):
        if not (ROOT / rel).is_file():
            probs.append(f"{DEPLOYERS}: {rel} does not exist")
    for name in sorted(set(re.findall(r"`(\w+\.s\.sol)`", doc))):
        if not (ROOT / VAULT_SCRIPTS / name).is_file():
            probs.append(f"{DEPLOYERS}: {name} is not in {VAULT_SCRIPTS}")
    routes, phases, scripts = deploy_routes()
    if f"`{DEPLOY_SH}" not in doc:
        probs.append(f"{DEPLOYERS} does not name {DEPLOY_SH}")
    for r in routes:
        if not re.search(rf"`(?:ROUTE=)?{re.escape(r)}`", doc):
            probs.append(f"{DEPLOYERS}: deploy.sh route {r} is not named")
    for p in phases:
        if not re.search(rf"`{p}`", doc):
            probs.append(f"{DEPLOYERS}: deploy.sh phase {p} is not named")
    for s in scripts:
        if s not in doc:
            probs.append(f"{DEPLOYERS}: {s}, which deploy.sh runs or prints, is not named")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-022 S4: caps


def script_caps():
    """{script: {window_days, tokens: {label: cap}, global: cap}} for every vault/script/*.s.sol that
    sets caps; amounts in whole units (USDC 6 decimals, ETH 18)."""
    out = {}
    for p in sorted((ROOT / VAULT_SCRIPTS).glob("*.s.sol")):
        src = p.read_text(encoding="utf-8")
        amt = r"([\w.]+(?: ether)?)"
        calls = re.findall(r"\.setCaps\(\s*(\w+(?:\(0\))?),\s*(\w+),\s*" + amt + r",\s*" + amt + r"\)", src)
        glob_calls = re.findall(r"\.setGlobalCaps\(\s*(\w+),\s*" + amt + r",\s*" + amt + r"\)", src)
        if not calls:
            continue
        win = re.search(r"uint64 constant CAP_WINDOW = (\d+) days;", src)
        def amount(v):
            m = re.fullmatch(r"([0-9_.]+)(e6| ether)", v)
            if not m:
                raise AssertionError(f"{p.name}: cannot read the amount {v!r}")
            return float(m.group(1).replace("_", ""))
        tokens = {}
        for tok, w, dep, rel in calls:
            label = "ETH" if tok == "address(0)" else "USDC"
            if w != "CAP_WINDOW":
                raise AssertionError(f"{p.name}: a cap window other than CAP_WINDOW")
            tokens[label] = (amount(dep), amount(rel))
        g = [(amount(d), amount(r)) for w, d, r in glob_calls]
        out[p.name] = {"window_days": int(win.group(1)) if win else None, "tokens": tokens, "global": g[0] if g else None}
    return out


V8_SCRIPT = "L1SigDeploy.s.sol"


def v8_largest_denoms():
    """(largest USDC, largest ETH) denomination in whole units, read from the v8 deploy script."""
    src = (ROOT / VAULT_SCRIPTS / V8_SCRIPT).read_text(encoding="utf-8")
    u = re.findall(r"ud\[\d\] = ([0-9_]+)e6;", src)
    e = re.findall(r"ed\[\d\] = ([0-9.]+) ether;", src)
    if not u or not e:
        raise AssertionError(f"{V8_SCRIPT}: cannot read its denominations")
    return max(float(x.replace("_", "")) for x in u), max(float(x) for x in e)


def problems_v8_caps(c, today, proposal):
    """The v8 script sets the recommended floor: 10x each token's largest denomination per day (deposit
    and release), the global cap the two floors together at the script's ETH weight ($3000), and the
    Caps row says so."""
    probs = []
    if not re.search(r"never below 10× its largest denomination", proposal):
        return [f"{DESIGN} §6.1a no longer proposes a floor of 10× the largest denomination"]
    lu, le = v8_largest_denoms()
    want_u, want_e = 10 * lu, 10 * le
    if c["tokens"].get("USDC") != (want_u, want_u) or c["tokens"].get("ETH") != (want_e, want_e):
        probs.append(f"{V8_SCRIPT}: caps {c['tokens']} are not the floor {want_u} dUSDC and {want_e} ETH")
    want_g = want_u + want_e * 3000
    if c["global"] != (want_g, want_g):
        probs.append(f"{V8_SCRIPT}: global caps {c['global']} are not the two floors together, {want_g} USD")
    m = re.search(r"v8 \(`L1SigDeploy\.s\.sol`[^)]*\): the floor of the next column, ([\d,]+) dUSDC and ([\d.]+) ETH per token per day, ([\d,]+) USD global", today)
    if not m:
        probs.append(f"{DESIGN} §6.1a Caps row does not state v8's caps as the floor")
    elif (float(m.group(1).replace(",", "")), float(m.group(2)), float(m.group(3).replace(",", ""))) != (want_u, want_e, want_g):
        probs.append(f"{DESIGN} §6.1a states v8's caps as {m.groups()}, the script sets {(want_u, want_e, want_g)}")
    return probs


def problems_caps(design_text, trust_text):
    probs = []
    caps = script_caps()
    if len(caps) < 3:
        probs.append(f"only {len(caps)} deploy scripts set caps")
    sec = section(design_text, r"^6\.1a Recommended defaults")
    if sec is None:
        return [f"{DESIGN} has no §6.1a"]
    row = next((r for r in table_rows(sec) if r and "Caps" in r[0]), None)
    if row is None or len(row) < 4:
        return [f"{DESIGN} §6.1a has no Caps row with code, proposal and reasoning"]
    today, proposal, reasoning = row[1], row[2], row[3]
    if not re.search(r"The Sepolia demo values are that deploy's own choice .*?, not defaults\.", sec):
        probs.append(f"{DESIGN} §6.1a does not say the deploy scripts' values are not the recommended defaults")
    m = re.search(r"([\d,]+) dUSDC and ([\d.]+) ETH per token per day, ([\d,]+) USD global", today)
    if not m:
        return [f"{DESIGN} §6.1a Caps row does not state the deploy scripts' values: {today!r}"]
    usdc, eth, glob = float(m.group(1).replace(",", "")), float(m.group(2)), float(m.group(3).replace(",", ""))
    for name, c in caps.items():
        if c["window_days"] != 1:
            probs.append(f"{name}: cap window {c['window_days']} days, the doc says per day")
        if name == V8_SCRIPT:
            probs += problems_v8_caps(c, today, proposal)
            continue
        if c["tokens"].get("USDC") != (usdc, usdc) or c["tokens"].get("ETH") != (eth, eth):
            probs.append(f"{name}: caps {c['tokens']} differ from the doc's {usdc} dUSDC and {eth} ETH")
        if c["global"] is not None and c["global"] != (glob, glob):
            probs.append(f"{name}: global caps {c['global']} differ from the doc's {glob} USD")
    win = re.search(r"Window (\d+) h", proposal)
    if not win or int(win.group(1)) != 24:
        probs.append(f"the proposed cap window is not 24 h, the scripts' window: {proposal!r}")
    for need in (r"10% of the vault's holdings", r"never below 10× its largest denomination", r"global release cap"):
        if not re.search(need, proposal):
            probs.append(f"the proposed cap default lacks {need!r}")
    if not re.search(r"at most about 20% of holdings", reasoning) or not re.search(r"lose all of a token in one window", reasoning):
        probs.append("the cap reasoning does not state its residual risk (20% a day; a small vault can lose a token in one window)")
    s6 = section(trust_text, r"^6\. Damage bounds") or ""
    if not re.search(rf"{m.group(1)} dUSDC and {m.group(2)} ETH per token per day, {m.group(3)} USD global", s6):
        probs.append(f"{TRUST} §6 does not repeat the scripts' cap values")
    if "DESIGN.md` §6.1a" not in s6:
        probs.append(f"{TRUST} §6 does not point to the defaults' reasoning (DESIGN.md §6.1a)")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-022 S7, RFP-021 F12, VS5: participants and the trust model


# SECURITY-AND-TRUST.md §7's participants, each with how USERS.md §1 names it. A new row needs an
# entry here (the test fails on an unknown row).
PARTICIPANT_WORDS = {
    "Light-client update submitter": r"light-client updater",
    "Beacon and execution endpoints": r"beacon",
    "Checkpoint source": r"checkpoint",
    "Claim relay": r"\brelays?\b",
    "Release relayer": r"release relayer",
    "Settlement service": r"settlement service",
    "Wrap runner": r"wrap runner",
    "Deposit-root attester": r"deposit-root key",
    "Update submitter (v4–v6), v7 signers": r"update key.*?v7|v7.*?update key",
    "LEZ sequencer": r"sequencer",
    "Ethereum and LEZ RPC providers": r"RPC",
}


def participants(trust_text):
    """[(participant, observes, safety or liveness)] of SECURITY-AND-TRUST.md §7."""
    sec = section(trust_text, r"^7\. What each off-chain participant observes")
    if sec is None:
        raise AssertionError(f"{TRUST} has no §7")
    return [(re.sub(r"`", "", r[0]), r[1], r[2]) for r in table_rows(sec) if len(r) >= 3]


def word_for(name):
    for k, w in PARTICIPANT_WORDS.items():
        if name.startswith(k):
            return w
    return None


def problems_user_participants(users_text, trust_text):
    probs = []
    s1 = section(users_text, r"^1\. What you trust")
    if s1 is None:
        return [f"{USERS} has no §1 trust section"]
    helpers = next((b for b in re.split(r"\n- ", s1) if b.startswith("**Helpers affect only whether and when, never where.**")), None)
    if helpers is None:
        probs.append(f"{USERS} §1 has no liveness-only statement (Helpers affect only whether and when)")
        helpers = ""
    for name, _, role in participants(trust_text):
        w = word_for(name)
        if w is None:
            probs.append(f"{TRUST} §7 row {name!r} has no entry in PARTICIPANT_WORDS")
            continue
        liveness_only = re.match(r"(?i)liveness only", role) is not None
        where = helpers if liveness_only else s1
        if not re.search(w, where, re.I | re.S):
            probs.append(f"{USERS} §1 does not name {name!r} ({'liveness only: in the helpers statement' if liveness_only else role})")
    return probs


# The RFP-022 trust model's list of what a user relies on, and how USERS.md §1 says each.
RELIES_ON = [("the proof system", r"proof systems?"), ("the Ethereum network", r"Ethereum"),
             ("the LEZ network", r"LEZ"), ("the issuer of the underlying ERC-20 token", r"issuer")]


def problems_user_trust_model(users_text, rfp_text):
    probs = []
    tm = section(rfp_text, r"^Trust model$") or ""
    relies = re.search(r"A user relies only on (.*?)\.", re.sub(r"\s+", " ", tm))
    if not relies:
        return ["RFP-022's Trust model no longer says what a user relies on"]
    s1 = section(users_text, r"^1\. What you trust") or ""
    bullet = next((b for b in re.split(r"\n- ", s1) if b.startswith("**What every version relies on:**")), "")
    for words, w in RELIES_ON:
        if words not in relies.group(1):
            probs.append(f"RFP-022's Trust model no longer lists {words!r}")
        if not re.search(w, bullet):
            probs.append(f"{USERS} §1 'What every version relies on' does not name {words}")
    if not re.search(r"\*\*Nobody who sends a transaction for you can redirect it\.\*\*", s1):
        probs.append(f"{USERS} §1 does not say that no submitter can redirect a transaction")
    return probs


def problems_trust_model_statements(text, where):
    """The trustless model and the liveness-only role, stated with the code's numbers."""
    probs = []
    core = read(ATTEST_CORE)
    size, floor = rust_const(core, "SYNC_COMMITTEE_SIZE"), rust_const(core, "MIN_SUPERMAJORITY")
    if not (3 * floor >= 2 * size > 3 * (floor - 1)):
        probs.append(f"MIN_SUPERMAJORITY {floor} is not two thirds of {size}")
    flat = re.sub(r"\s+", " ", text)
    if not re.search(rf"two thirds of {size}", flat):
        probs.append(f"{where}: does not state the sync committee's two thirds of {size}")
    if not re.search(r"checkpoint", flat):
        probs.append(f"{where}: does not name the checkpoint as a trusted input")
    if not re.search(r"(?i)cannot (?:forge|redirect)|can only (?:stop|delay|send it or not)|never where", flat):
        probs.append(f"{where}: does not say an off-chain participant can only delay, never forge or redirect")
    return probs


# ---------------------------------------------------------------------------------------------
# Decision log (RFP-022 Sup4, RFP-021 Sup11)


ENTRY = re.compile(r"^\*\*(D\d+) \(([^)]*)\)\. (.*?)\*\*(.*?)(?=^\*\*D\d+ \(|^## |\Z)", re.M | re.S)

# Reconstructed entries whose sources, in this tree, name no alternative or no reason: the field
# each lacks. Never an entry that is not reconstructed (D37 on). The test fails when an entry
# listed here gains the field or stops being reconstructed, so the list cannot go stale.
NO_RECORD = {
    "D14": {"options"}, "D17": {"options"}, "D19": {"options"}, "D22": {"options"},
    "D24": {"options"}, "D29": {"options", "rationale"}, "D30": {"options"},
    "D32": {"options"}, "D34": {"options", "rationale"}, "D35": {"options", "rationale"},
    "D36": {"options", "rationale"},
}


def decision_entries(text):
    out = []
    for m in ENTRY.finditer(text):
        did, meta, title, body = m.group(1), m.group(2), m.group(3), m.group(4)
        fields = {f.strip() for f in re.findall(r"^- ([A-Z][A-Za-z0-9 ()–-]*?):", body, re.M)}
        inline = re.findall(r"\b(Source|Why|Alternatives|Trade-off):", body)
        out.append({"id": did, "meta": meta, "title": title, "body": body, "fields": fields | set(inline)})
    return out


def entry_has(e):
    f = e["fields"]
    return {
        "context": bool(e["title"].strip()) or any(x.startswith("Context") for x in f),
        "choice": bool(e["title"].strip()),
        "options": any(x.startswith(("Alternatives", "Options")) for x in f),
        "rationale": any(x.startswith("Why") for x in f),
    }


def problems_decision_log(text):
    probs = []
    entries = decision_entries(text)
    if len(entries) < 30:
        return [f"only {len(entries)} decision entries read"]
    ids = [int(e["id"][1:]) for e in entries]
    if ids != list(range(1, len(ids) + 1)):
        probs.append(f"decision ids are not D1..D{len(ids)} in order: {ids}")
    for e in entries:
        if not re.match(r"20\d\d-\d\d-\d\d", e["meta"]):
            probs.append(f"{e['id']}: no date")
        reconstructed = "reconstructed" in e["meta"]
        excused = NO_RECORD.get(e["id"], set())
        if excused and not reconstructed:
            probs.append(f"{e['id']}: in NO_RECORD but not reconstructed")
        has = entry_has(e)
        for part, ok in has.items():
            if not ok and part not in excused:
                probs.append(f"{e['id']}: no {part} ({'Alternatives' if part == 'options' else 'Why' if part == 'rationale' else 'title'})")
            if ok and part in excused:
                probs.append(f"{e['id']}: has {part} now; take it out of NO_RECORD")
        if "Source" not in e["fields"]:
            probs.append(f"{e['id']}: no Source")
    for did in NO_RECORD:
        if did not in {e["id"] for e in entries}:
            probs.append(f"NO_RECORD names {did}, which is not in the log")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-021 F12


# The RFP-021 off-chain roles the code has, each with the §7 participant that covers it.
RFP021_ROLES = [
    ("lc-follower `operator` (the update submitter)", FOLLOWER_CONFIG, r"pub operator: String", "Light-client update submitter"),
    ("lc-follower `beacon_rpc`", FOLLOWER_CONFIG, r"pub beacon_rpc: Vec<String>", "Beacon and execution endpoints"),
    ("lc-follower `execution_rpc`", FOLLOWER_CONFIG, r"pub execution_rpc: Vec<String>", "Beacon and execution endpoints"),
    ("lez_light_client's dependency `beacon_api_module` (it reads beacon endpoints)", "modules/lez_light_client/metadata.json", r'"dependencies": \["beacon_api_module"\]', "Beacon and execution endpoints"),
    ("the caller of `Instruction::Init` (the checkpoint)", ATTEST_CORE, r"\bInit \{ config: InstanceConfig, bootstrap: Vec<u8> \}", "Checkpoint source"),
    ("the LEZ sequencer the submitter sends to", FOLLOWER_CONFIG, r"pub lez_rpc: String", "LEZ sequencer"),
]


def problems_rfp021_participants(trust_text):
    probs = []
    rows = participants(trust_text)
    if len(rows) < 8:
        return [f"only {len(rows)} participants read from {TRUST} §7"]
    for name, observes, role in rows:
        if not re.search(r"(?i)\b(safety|liveness)\b", role):
            probs.append(f"{TRUST} §7 {name!r}: neither safety nor liveness ({role!r})")
        if not observes.strip():
            probs.append(f"{TRUST} §7 {name!r}: nothing stated as observed")
    for role, src, pattern, covered in RFP021_ROLES:
        if not re.search(pattern, read(src)):
            probs.append(f"{src} no longer has {role}: update RFP021_ROLES")
        if not any(n.startswith(covered) or covered in n for n, _, _ in rows):
            probs.append(f"{role} has no row in {TRUST} §7 (looked for {covered!r})")
    s8 = section(trust_text, r"^8\. Can anyone block a user\?")
    if s8 is None or "**As a class:**" not in s8:
        probs.append(f"{TRUST} §8 does not justify the class of participants (As a class)")
    elif not re.search(r"(?i)anyone runs `lez-bridge attest update-public`", s8):
        probs.append(f"{TRUST} §8 does not say anyone can take over from our light-client follower")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-021 Sup3: the core module and the consumer's calls


def problems_core_module_doc(spec_text):
    probs = []
    sec = section(spec_text, r"lez_light_client")
    if sec is None:
        return [f"{SPEC} has no section on the core module lez_light_client"]
    methods, events = lidl(LC_LIDL)
    if len(methods) < 20 or len(events) < 3:
        probs.append(f"read only {len(methods)} methods and {len(events)} events from {LC_LIDL}")
    for name in methods + events:
        if not re.search(r"`" + name + r"[`(]", sec):
            probs.append(f"lez_light_client.{name} is not in {SPEC}'s core-module section")
    return probs


def problems_consumer_calls(spec_text):
    probs = []
    idl = json.loads(read(ATTEST_IDL))
    query = next(t for t in idl["types"] if t["name"] == "Query")
    names = [v["name"] for v in query["variants"]]
    if not names:
        return ["no Query variants in the IDL"]
    s7 = section(spec_text, r"^7\. Statements offered to consumers") or ""
    for q in names:
        if not re.search(r"`" + q + r"[`(]", s7):
            probs.append(f"Query::{q} (a consumer's call) is not in {SPEC} §7")
    core = read(ATTEST_CORE)
    for helper in re.findall(r"pub fn (assert_\w+)\(", core):
        if f"`{helper}`" not in s7 and f"`eth_attest_core::{helper}`" not in s7:
            probs.append(f"eth_attest_core::{helper} (builds a consumer's query) is not in {SPEC} §7")
    for kind in ("StorageStatement", "AccountStatement", "LogStatement"):
        word = kind.replace("Statement", "").lower()
        if not re.search(rf"RFP021/statement/{word}/v1|\.\.\./{word}/v1", s7):
            probs.append(f"{kind}'s statement-id tag is not in {SPEC} §7")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-021 Sup4: the Recommended Consumer Pattern


def codes():
    """[(number, text)] of `Code::ALL`, in order, from `Code::prefix`."""
    src = read(CODES)
    n = int(re.search(r"pub const ALL: \[Code; (\d+)\]", src).group(1))
    order = re.findall(r"Code::(\w+),", re.search(r"pub const ALL: \[Code; \d+\] = \[(.*?)\];", src, re.S).group(1))
    prefix = dict(re.findall(r'Code::(\w+) => "RFP021-E\d\d ([^"]+)"', src))
    nums = dict(re.findall(r'Code::(\w+) => "RFP021-E(\d\d) ', src))
    if len(order) != n:
        raise AssertionError(f"Code::ALL lists {len(order)} codes, its type says {n}")
    return [(int(nums[c]), prefix[c]) for c in order]


# RFP-021 Sup4's own list, each with the anchor in §9 that covers it.
SUP4_POINTS = [
    ("enforcing uniqueness with a nullifier keyed on the statement identifier", r"\*\*Enforce uniqueness\.\*\* Key a nullifier PDA on the statement id"),
    ("verifying the chain binding matches the consumer's expectation", r"\*\*Check the chain binding\.\*\*"),
    ("handling each typed error code", r"\*\*Handle each typed code\*\*"),
    ("refuse the action, never fall back to an unverified input", r"\*\*When an attestation cannot be produced, refuse the action\.\*\* Never fall back to an unverified input"),
]


def problems_consumer_pattern(spec_text, rfp_text):
    probs = []
    sup4 = rfp_item(rfp_text, "Supportability", 4)
    s9 = section(spec_text, r"Recommended Consumer Pattern")
    if s9 is None:
        return [f"{SPEC} has no Recommended Consumer Pattern section"]
    for words, anchor in SUP4_POINTS:
        if words not in sup4:
            probs.append(f"RFP-021 Sup4 no longer lists {words!r}: update SUP4_POINTS")
        if not re.search(anchor, s9):
            probs.append(f"{SPEC} §9 lacks {words!r}")
    table = {}
    for r in table_rows(s9):
        m = re.match(r"E(\d\d) (.+)$", r[0]) if r else None
        if m and len(r) >= 3:
            table[int(m.group(1))] = (m.group(2).strip(), r[2])
    cs = codes()
    if len(cs) != 13:
        probs.append(f"Code::ALL has {len(cs)} codes, this test was written for 13")
    # the codes a consumer's own query (`AssertAnchor`, `AssertInstance`) can raise
    q = re.search(r"fn query\(.*?\n\}", read("lez-bridge/attest/program/src/lib.rs"), re.S).group(0)
    raised = sorted({int(x) for x in re.findall(r"RFP021-E(\d\d)", q)})
    if len(raised) < 4:
        probs.append(f"read only {raised} from the program's query")
    for n, text in cs:
        if n not in table:
            probs.append(f"RFP021-E{n:02} {text} is not in {SPEC} §9")
            continue
        if table[n][0] != text:
            probs.append(f"E{n:02} reads {table[n][0]!r} in §9, Code::prefix says {text!r}")
        action = table[n][1].strip()
        if not action:
            probs.append(f"E{n:02}: no action")
        elif n in raised and re.fullmatch(r"(?i)operators:[^;]*", action):
            probs.append(f"E{n:02}: a consumer's query raises it, but §9 gives operators only ({action!r})")
    for n in table:
        if n not in {c for c, _ in cs}:
            probs.append(f"§9 lists E{n:02}, which Code::ALL does not have")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-021 Sup5 / Sup7: the follower


def follower_commands():
    usage = re.search(r"usage: lc-follower ([\w|]+) --config", read(FOLLOWER_MAIN)).group(1)
    return usage.split("|")


def problems_follower_commands(operators_text):
    probs = []
    cmds = follower_commands()
    named = set()
    for span in code_spans(operators_text):
        m = re.match(r"lc-follower ([\w|]+)", span)
        if m:
            named |= set(m.group(1).split("|"))
    for c in cmds:
        if c not in named:
            probs.append(f"lc-follower {c} is not named in {OPERATORS}")
    if not names_path(operators_text, OPERATORS, FOLLOWER_README):
        probs.append(f"{OPERATORS} does not name the follower's journey, {FOLLOWER_README}")
    return probs


def readme_defaults(readme):
    """{key: stated default} from the follower README's Configure step."""
    step = re.search(r"\*\*Configure\.\*\*(.*?)\n\d\. \*\*", readme, re.S).group(1)
    opt = re.search(r"Optional:(.*?)A password is never a setting", step, re.S).group(1)
    out = {}
    for key, paren in re.findall(r"`(\w+)`(?:\s*\(([^()]*(?:\([^()]*\)[^()]*)*)\))?", opt):
        if not paren:
            out[key] = None
            continue
        lst = re.search(r"`(\[.*?\])`", paren)
        if lst:
            out[key] = json.loads(lst.group(1))
            continue
        m = re.search(r"default (\d+)", paren) or re.search(r"^(\d+)", paren.strip()) or re.search(r"^(true|false)", paren.strip())
        if m:
            v = m.group(1)
            out[key] = v == "true" if v in ("true", "false") else int(v)
    required = set(re.findall(r'"(\w+)":', re.search(r"```json(.*?)```", step, re.S).group(1)))
    return out, required


def problems_follower_settings(readme, module_text):
    probs = []
    src = read(FOLLOWER_CONFIG)
    defaults = serde_defaults(src, "Config")
    fields = [n for n, _, _, _ in struct_fields(src, "Config")]
    stated, required = readme_defaults(readme)
    if len(fields) < 20:
        probs.append(f"read only {len(fields)} follower settings")
    for f in fields:
        if f in defaults and f in stated:
            want = defaults[f]
            if f == "balance_floor":
                want = int(want)
            if want is not None and stated[f] != want:
                probs.append(f"follower {f}: default {want!r} in config.rs, the README says {stated[f]!r}")
        elif f in defaults and f not in required:
            probs.append(f"follower setting {f} is in neither the README's example nor its optional settings")
        elif f not in defaults and f not in required:
            probs.append(f"required follower setting {f} is not in the README's example config")
    # the light-client module's follower job (lc_configure) and its settings
    sec = section(module_text, r"lez_light_client")
    if sec is None:
        return probs + [f"{OPERATOR_MODULE} has no section on the lez_light_client follower job"]
    job = read(LC_JOB)
    jdefaults = serde_defaults(job, "JobConfig")
    fields = [(f, t) for f, t, _, _ in struct_fields(job, "JobConfig") if t.strip() != "Wallet"]
    fields += [("wallet." + n, t) for n, t, _, _ in struct_fields(job, "Wallet")]
    if len(fields) < 24:
        probs.append(f"read only {len(fields)} lc_configure settings")
    rows = table_rows(sec)
    for f, _ in fields:
        if not re.search(r"`" + re.escape(f) + r"`", sec):
            probs.append(f"lc_configure setting {f} is not in {OPERATOR_MODULE}'s lez_light_client section")
    for f, want in jdefaults.items():
        if f in defaults:
            if want != defaults[f]:
                probs.append(f"lc_configure {f} default {want!r} differs from the follower's {defaults[f]!r}")
            continue
        if want is None:
            continue
        row = " ".join(r[1] for r in rows if len(r) > 1 and f"`{f}`" in r[0])
        text = str(want).lower() if isinstance(want, bool) else str(want)
        if isinstance(want, str):
            ok = "default" in row and f'"{want}"' in row
        else:
            ok = re.search(rf"default {re.escape(text)}\b", row)
        if not ok:
            probs.append(f"lc_configure {f}: default {text} in job.rs, the doc says {row!r}")
    follower_row = " ".join(r[1] for r in rows if len(r) > 1 and "`poll_s`" in r[0])
    m = re.search(r"defaults \(([^)]*)\)", follower_row)
    shared = [f for f in ("poll_s", "finality_interval_s", "max_defer_s", "balance_floor", "ws_margin_s", "min_signers",
                          "period_margin_s", "alarm_warn_h", "alarm_page_h", "alarm_emergency_h", "alarm_stop_h")]
    want = ", ".join(f'"{defaults[f]}"' if isinstance(defaults[f], str) else str(defaults[f]) for f in shared)
    if not m or m.group(1) != want:
        probs.append(f"the shared follower settings' defaults should read ({want}); the doc: {m.group(1) if m else None!r}")
    for call in ("lc_configure", "lc_start", "lc_stop", "lc_status", "lc_run_once", "lc_plan"):
        if not re.search(r"\b" + call + r"\b", sec):
            probs.append(f"{call} is not in {OPERATOR_MODULE}'s lez_light_client section")
    return probs


# RFP-021 Sup7's own list, each with the anchor text in OPERATORS.md §1–§2.
SUP7_POINTS = [
    ("what running an operator costs", r"\*\*Cost:\*\*"),
    ("at what cadence updates should be submitted", r"\*\*Cadence:\*\*"),
    ("how anyone can start one without permission", r"Anyone may then start one"),
    ("a consensus endpoint and LEZ gas", r"a beacon endpoint, a public LEZ account with gas"),
    ("no standing on Ethereum", r"no registration, allowlist or standing on Ethereum"),
    ("what an operator should expect when others are running one concurrently", r"\*\*Concurrency:\*\*"),
    ("how to detect that an instance has stalled", r"\*\*Detecting a stall:\*\*"),
    ("no party is obliged to operate", r"No party is obliged to operate"),
    ("liveness rests on interested parties choosing to spend the gas", r"liveness rests on interested parties choosing to spend the gas"),
]


def problems_operator_role(operators_text, rfp_text):
    probs = []
    sup7 = rfp_item(rfp_text, "Supportability", 7)
    s1 = section(operators_text, r"^1\. Who may operate") or ""
    s2 = section(operators_text, r"^2\. Light-client follower") or ""
    both = s1 + s2
    for words, anchor in SUP7_POINTS:
        if words not in sup7:
            probs.append(f"RFP-021 Sup7 no longer says {words!r}: update SUP7_POINTS")
        if not re.search(anchor, both):
            probs.append(f"{OPERATORS} §1–§2 does not cover {words!r}")
    defaults, job = serde_defaults(read(FOLLOWER_CONFIG), "Config"), serde_defaults(read(LC_JOB), "JobConfig")
    defer, interval = defaults["max_defer_s"], defaults["finality_interval_s"]
    for k in ("max_defer_s", "finality_interval_s"):
        if job[k] != defaults[k]:
            probs.append(f"{k}: lc-follower {defaults[k]}, the module's job {job[k]}")
    flat = re.sub(r"\s+", " ", s2)
    m = re.search(r"default `max_defer_s` (\d+): on average (\d+) s with one operator, (\d+)/\(n\+1\) s with n", flat)
    if not m:
        probs.append(f"{OPERATORS} §2 does not state the deferral's default and average")
    else:
        if int(m.group(1)) != defer or int(m.group(3)) != defer:
            probs.append(f"{OPERATORS} §2: max_defer_s {m.group(1)}, the follower's default is {defer}")
        if int(m.group(2)) * 2 != defer:
            probs.append(f"{OPERATORS} §2: the average {m.group(2)} s is not half of {defer}")
    tag = re.search(r'sha256\(&\[b"([^"]+)"', read(FOLLOWER_PLAN)).group(1)
    if f'SHA256("{tag}"' not in flat:
        probs.append(f"{OPERATORS} §2 does not give the deferral's tag {tag}")
    m = re.search(r"\*\*Cadence:\*\* every (\d+) minutes", flat)
    if not m or int(m.group(1)) * 60 != interval:
        probs.append(f"{OPERATORS} §2's cadence is not the follower's finality_interval_s {interval} s")
    m = re.search(r"more than about (\d+) slots \(an hour\)", flat)
    if not m:
        probs.append(f"{OPERATORS} §2 gives no stall threshold")
    else:
        slots, slot_s, epoch_s = int(m.group(1)), 12, 32 * 12
        worst = interval + defer + 3 * epoch_s  # cadence, deferral, Ethereum's finality (2 epochs) and one epoch
        if slots * slot_s != 3600:
            probs.append(f"{slots} slots of {slot_s} s is not an hour")
        if slots * slot_s < worst:
            probs.append(f"the stall threshold {slots * slot_s} s is below a healthy follower's worst lag {worst} s")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-021 Sup6: the trust assumptions document


# RFP-021 Sup6's own clauses, each with the section of SECURITY-AND-TRUST.md that covers it.
SUP6_POINTS = [
    ("the honest sync-committee supermajority assumption and the cost of the attack it admits", r"^5\.3 What a colluding sync committee can do"),
    ("the weak-subjectivity checkpoint, who supplies it and how a verifier confirms it independently", r"^4\. Roles"),
    ("what an attestation does and does not prove", r"^5\.4 What an attestation proves, and what it does not"),
    ("what every off-chain participant in the design can observe", r"^7\. What each off-chain participant observes"),
    ("whether each can affect safety or only liveness", r"^7\. What each off-chain participant observes"),
    ("the conditions under which the guarantees degrade or fail", r"^10\. Conditions under which the guarantees degrade or fail"),
]


def problems_trust_document(trust_text, spec_text, rfp_text):
    probs = []
    sup6 = rfp_item(rfp_text, "Supportability", 6)
    for words, where in SUP6_POINTS:
        if words not in sup6:
            probs.append(f"RFP-021 Sup6 no longer says {words!r}: update SUP6_POINTS")
        if section(trust_text, where) is None:
            probs.append(f"{TRUST} has no section {where!r} for {words!r}")
    core = read(ATTEST_CORE)
    floor, size = rust_const(core, "MIN_SUPERMAJORITY"), rust_const(core, "SYNC_COMMITTEE_SIZE")
    s53 = re.sub(r"\s+", " ", section(trust_text, r"^5\.3 ") or "")
    if f"draws {floor} seats" not in s53 or f"{size} seats a period" not in s53:
        probs.append(f"§5.3 does not quantify the attack at the code's floor {floor} of {size}")
    if not re.search(r"probability about [\d.]+ × 10⁻[⁰¹²³⁴⁵⁶⁷⁸⁹]+", s53) or not re.search(r"two thirds of all stake", s53):
        probs.append("§5.3 gives no figure for the attack (probability and stake share)")
    s4 = section(trust_text, r"^4\. Roles") or ""
    if not re.search(r"Instance creator / checkpoint source \| anyone may `Init`", s4):
        probs.append(f"{TRUST} §4 does not say who supplies the checkpoint")
    if "LIGHT-CLIENT-SPEC.md](LIGHT-CLIENT-SPEC.md) §6" not in trust_text:
        probs.append(f"{TRUST} does not point to how a verifier confirms the checkpoint ({SPEC} §6)")
    s6 = section(spec_text, r"^6\. The checkpoint") or ""
    if "**How a verifier confirms it independently" not in s6:
        probs.append(f"{SPEC} §6 does not give the checkpoint check")
    ws = re.search(r"if evm_chain_id == 1 \{ ([\d_]+) \} else \{ ([\d_]+) \}", core)
    main_ws, other_ws = (int(x.replace("_", "")) for x in ws.groups())
    if f"{main_ws:,} epochs" not in s6 or f"{other_ws:,} epochs" not in s6:
        probs.append(f"{SPEC} §6 does not give ws_epochs {main_ws:,} and {other_ws:,}")
    return probs


# ---------------------------------------------------------------------------------------------
# RFP-021 VS4: a colluding committee and what bounds a consumer's exposure


# How §5.3 names each consumer-side bound, and what in the code it is. A bound marked built must
# exist; one marked DESIGNED must not exist yet (else the document is behind the code).
VS4_BOUNDS = [
    (r"freeze each half \(built\)", [(VAULT, r"function freeze\("), (VAULT, r"function freezeAll\("), (BRIDGE_PROGRAM, r"\bFreeze \{ eth_token")]),
    (r"vault release caps and release delay \(built\)", [(VAULT, r"function setCaps\(address token, uint64 window, uint256 depositCap, uint256 releaseCap\)"), (VAULT, r"function setReleaseDelay\(")]),
]
VS4_DESIGNED = [
    (r"an optional LEZ\s+claim cap and a minimum anchor age \(DESIGNED", [(BRIDGE_PROGRAM, r"(?i)claim_cap|anchor_age")]),
    (r"a participation floor of 427 instead of 342 \(DESIGNED", [(ATTEST_CORE, r"\b427\b")]),
]


def problems_committee_failure_modes(trust_text, spec_text):
    probs = []
    s53 = section(trust_text, r"^5\.3 What a colluding sync committee can do")
    if s53 is None:
        return [f"{TRUST} has no §5.3"]
    for anchor in (r"\*\*On the light client:\*\*", r"\*\*On the bridge \(v6, v7\):\*\*", r"\*\*What a consumer can do:\*\*"):
        if not re.search(anchor, s53):
            probs.append(f"§5.3 lacks {anchor}")
    can_do = re.search(r"\*\*What a consumer can do:\*\*(.*)", s53, re.S)
    can_do = re.sub(r"\s+", " ", can_do.group(1)) if can_do else ""
    built = re.findall(r"[^;:]*\(built\)", can_do)
    mapped = 0
    for anchor, where in VS4_BOUNDS:
        if not re.search(anchor, can_do):
            probs.append(f"§5.3 no longer states {anchor!r}: update VS4_BOUNDS")
            continue
        mapped += 1
        for rel, pat in where:
            if not re.search(pat, read(rel)):
                probs.append(f"§5.3 calls {anchor!r} built, but {rel} has no {pat!r}")
    if mapped != len(built):
        probs.append(f"§5.3 marks {len(built)} bounds built, {mapped} are mapped to code: update VS4_BOUNDS")
    for anchor, where in VS4_DESIGNED:
        if not re.search(anchor, can_do):
            probs.append(f"§5.3 no longer lists {anchor!r} as designed")
        for rel, pat in where:
            if re.search(pat, read(rel)):
                probs.append(f"§5.3 calls {anchor!r} designed, but {rel} has {pat!r}: update the document")
    s9 = section(spec_text, r"Recommended Consumer Pattern") or ""
    if not re.search(r"\*\*Bound your exposure\*\* to a colluding committee", s9) or "SECURITY-AND-TRUST.md) §5.3" not in s9:
        probs.append(f"{SPEC} §9 does not tell a consumer to bound its exposure (§5.3)")
    return probs


# ---------------------------------------------------------------------------------------------
# The tests


class DocTests(unittest.TestCase):
    maxDiff = None

    @classmethod
    def setUpClass(cls):
        cls.cli = Cli()

    def check(self, probs, mutated):
        """`probs` (the tree) is empty; `mutated` (the same check on a document with one required
        item taken out) is not."""
        self.assertEqual(probs, [])
        self.assertNotEqual(mutated, [], "the check does not notice a removed item")

    # -- RFP-022 ------------------------------------------------------------------------------

    def test_rfp022_r13_every_cli_subcommand_documented(self):
        """Every `lez-bridge` subcommand (the clap `Command` enum) is named in the user, operator or
        deployer document; only hidden `Tests only` commands are exempt."""
        cli, docs = self.cli, cli_doc_set()
        self.assertGreaterEqual(len(cli.main), 30)
        self.assertIn(OPERATOR_MODULE, docs, f"{OPERATORS} must name {OPERATOR_MODULE}")
        cut = {k: drop(v, r"lez-bridge balances\b") for k, v in docs.items() if "lez-bridge balances" in v}
        self.check(problems_cli_documented(cli, docs, "main"), problems_cli_documented(cli, {**docs, **cut}, "main"))
        for rel, text in docs.items():
            self.assertEqual(problems_cli_flags(cli, text, rel), [])

    def test_rfp022_r13_every_operator_job_and_setting_documented(self):
        """docs/OPERATOR.md (named by OPERATORS.md) has a section for every operator-module job that
        takes settings, every setting of each with the module's defaults, and every module call."""
        ops, mod = read(OPERATORS), read(OPERATOR_MODULE)
        cut = drop(mod, r"\| `relay\.max_tx_bytes` \|[^\n]*\n")
        self.check(problems_operator_jobs(ops, mod), problems_operator_jobs(ops, cut))
        cut2 = drop(mod, r"(?m)^## `?outbound_watch`?.*$")
        self.assertNotEqual(problems_operator_jobs(ops, cut2), [])

    @needs_held_back(RFP022)
    def test_rfp022_r14_deployer_doc_covers_each_listed_step(self):
        """DEPLOYERS.md covers each step RFP-022 Reliability #14 lists (tokens, fees, the admin and
        freeze authorities, the finality depth), found by its anchor text."""
        doc, rfp = read(DEPLOYERS), read(RFP022)
        self.check(problems_deployer_steps(rfp, doc), problems_deployer_steps(rfp, drop(doc, r"\*\*Routing:\*\*")))

    def test_rfp022_r14_every_deployer_command_exists_in_code(self):
        """Every `lez-bridge` command and flag DEPLOYERS.md shows exists in the CLI, every vault call
        in BridgeVault.sol, every script named exists, and deploy/deploy.sh's phases, routes and forge
        scripts are all named."""
        doc = read(DEPLOYERS)
        mutated = doc.replace("`registerToken(", "`registerTokens(", 1)
        self.check(problems_deployer_commands(self.cli, doc), problems_deployer_commands(self.cli, mutated))
        self.assertNotEqual(problems_deployer_commands(self.cli, doc.replace("--attest-program", "--attest-prog", 1)), [])
        self.assertNotEqual(problems_deployer_commands(self.cli, doc.replace("`lez-bridge set-freezer`", "`lez-bridge set-freezr`", 1)), [])

    def test_rfp022_s4_documented_cap_values_match_the_deploy_scripts(self):
        """Every deploy script that sets caps sets the values DESIGN.md §6.1a states as in code
        today, over the proposed 24 h window; the proposed defaults and their reasoning are stated.
        Not checked: that the scripts set the proposed defaults. They do not (per token they allow
        5× the largest denomination a day, below the proposal's 10× floor), and §6.1a says the demo
        values are that deploy's own choice, not defaults; the test checks that it says so."""
        design, trust = read(DESIGN), read(TRUST)
        self.check(problems_caps(design, trust), problems_caps(design.replace("5 ETH per token per day", "6 ETH per token per day", 1), trust))

    @needs_held_back(RFP022)
    def test_rfp022_s7_user_doc_states_trust_model_and_each_participant_role(self):
        """USERS.md §1 states the trust model (what a user relies on, as RFP-022's Trust model lists
        it; no submitter can redirect) and names every participant of SECURITY-AND-TRUST.md §7,
        each liveness-only one in its liveness-only statement."""
        users, trust, rfp = read(USERS), read(TRUST), read(RFP022)
        self.check(problems_user_participants(users, trust), problems_user_participants(users.replace("the release relayer", "the relayer", 1), trust))
        self.check(problems_user_trust_model(users, rfp), problems_user_trust_model(users.replace("issuer", "maker"), rfp))
        self.check(problems_trust_model_statements(section(users, r"^1\. What you trust"), USERS),
                   problems_trust_model_statements(section(users, r"^1\. What you trust").replace("two thirds of 512", "most of 512"), USERS))

    def test_rfp022_sup4_decision_log_entries_complete(self):
        """Every entry of docs/DECISIONS.md has a date, its context and choice (the entry's title), the
        options considered (Alternatives), the rationale (Why) and a source; ids run D1, D2, … with
        none missing. Exceptions: reconstructed entries whose sources record no alternative or no
        reason (NO_RECORD, checked against the log). Whether the log is current at the last milestone
        cannot be decided from the repository (no milestone tag or delivery date is recorded), so
        it is not tested."""
        log = read(DECISIONS)
        self.check(problems_decision_log(log), problems_decision_log(drop(log, r"(?m)^- Why: RFP-022 S8 and RFP-021 VS3\.\n")))

    # -- RFP-021 ------------------------------------------------------------------------------

    def test_rfp021_f12_every_offchain_participant_safety_or_liveness(self):
        """SECURITY-AND-TRUST.md §7 has a row, with what it observes and whether it affects safety or
        only liveness, for every off-chain role the RFP-021 code has (the follower's submitter and
        endpoints, the beacon module, the checkpoint's caller, the sequencer), and §8 justifies that
        the class cannot block an attestation for good."""
        trust = read(TRUST)
        self.check(problems_rfp021_participants(trust), problems_rfp021_participants(drop(trust, r"(?m)^\| Checkpoint source at `Init` \|[^\n]*\n")))

    def test_rfp021_sup3_every_core_module_call_in_developer_doc(self):
        """Every method and event of the core module lez_light_client (its .lidl) is described in
        LIGHT-CLIENT-SPEC.md's core-module section."""
        spec = read(SPEC)
        self.check(problems_core_module_doc(spec), problems_core_module_doc(drop(spec, r"`attest_log\(")))

    def test_rfp021_sup3_every_consumer_query_in_developer_doc(self):
        """A consuming LEZ program's calls are in LIGHT-CLIENT-SPEC.md §7: every `Query` of the
        attestation program's IDL, the `eth_attest_core` helpers that build them, and the three
        statement kinds' id tags."""
        spec = read(SPEC)
        self.check(problems_consumer_calls(spec), problems_consumer_calls(drop(spec, r"`AssertInstance\(")))

    @needs_held_back(RFP021)
    def test_rfp021_sup4_consumer_pattern_names_every_typed_code(self):
        """LIGHT-CLIENT-SPEC.md §9 "Recommended Consumer Pattern" covers each point RFP-021 Sup4 lists,
        and its table has every code of `Code::ALL`, with the code's own text and an action for a
        consumer."""
        spec, rfp = read(SPEC), read(RFP021)
        self.check(problems_consumer_pattern(spec, rfp), problems_consumer_pattern(drop(spec, r"(?m)^ *\| E13 [^\n]*\n"), rfp))
        self.assertNotEqual(problems_consumer_pattern(spec.replace("E05 inclusion proof invalid", "E05 inclusion invalid"), rfp), [])

    def test_rfp021_sup5_every_attest_and_follower_command_documented(self):
        """Every `lez-bridge attest` subcommand is named in the user, operator, deployer or
        light-client document with flags that exist, and every `lc-follower` subcommand in
        OPERATORS.md, which names the follower's journey."""
        cli = self.cli
        docs = {**cli_doc_set(), SPEC: read(SPEC)}
        self.assertGreaterEqual(len(cli.attest), 9)
        cut = {k: v.replace("attest prove-log", "attest prove") for k, v in docs.items()}
        self.check(problems_cli_documented(cli, docs, "attest"), problems_cli_documented(cli, cut, "attest"))
        self.assertEqual(problems_cli_flags(cli, docs[SPEC], SPEC), [])
        ops = read(OPERATORS)
        self.check(problems_follower_commands(ops), problems_follower_commands(ops.replace("lc-follower check|once|run|status", "lc-follower check|run|status")))

    def test_rfp021_sup5_follower_settings_and_defaults_documented(self):
        """Every lc-follower setting is in its README with config.rs's default, and every setting of
        the light-client module's follower job (`lc_configure`) and its calls are in docs/OPERATOR.md."""
        readme, mod = read(FOLLOWER_README), read(OPERATOR_MODULE)
        self.check(problems_follower_settings(readme, mod), problems_follower_settings(readme.replace("`max_defer_s` (300)", "`max_defer_s` (120)"), mod))
        self.assertNotEqual(problems_follower_settings(readme, drop(mod, r"`lez_confirmations`")), [])

    @needs_held_back(RFP021)
    def test_rfp021_sup6_trust_document_covers_each_listed_point(self):
        """SECURITY-AND-TRUST.md has a section for each clause of RFP-021 Sup6, with the attack
        quantified at the code's floor (MIN_SUPERMAJORITY of SYNC_COMMITTEE_SIZE) and the checkpoint
        check and weak-subjectivity bound (`ws_epochs`) in LIGHT-CLIENT-SPEC.md §6, which it names.
        Not checked: an ETH figure for bribing the committee, which §5.3 says it does not give."""
        trust, spec, rfp = read(TRUST), read(SPEC), read(RFP021)
        self.check(problems_trust_document(trust, spec, rfp), problems_trust_document(trust, spec.replace("3,532 epochs", "3,600 epochs"), rfp))

    @needs_held_back(RFP021)
    def test_rfp021_sup7_operator_role_points_and_cadence_match_the_follower(self):
        """OPERATORS.md §1–§2 covers each point of RFP-021 Sup7, and its deferral, cadence and stall
        threshold equal the follower's defaults (lc-follower and the module's job)."""
        ops, rfp = read(OPERATORS), read(RFP021)
        self.check(problems_operator_role(ops, rfp), problems_operator_role(ops.replace("**Cadence:** every 30 minutes", "**Cadence:** every 20 minutes"), rfp))

    def test_rfp021_sup11_decision_log_entries_complete(self):
        """As test_rfp022_sup4_decision_log_entries_complete (one log answers both RFPs): every entry
        has context, options, choice and rationale. The log's currency at each milestone delivery is
        not tested: the repository records no milestone date."""
        log = read(DECISIONS)
        self.check(problems_decision_log(log), problems_decision_log(log.replace("**D9 (", "**D90 (", 1)))

    def test_rfp021_vs4_colluding_committee_bounds_exist_in_code(self):
        """SECURITY-AND-TRUST.md §5.3 states what a colluding committee can do to the light client and
        to the bridge, and what a consumer can do; each bound it calls built exists in the vault or
        the bridge program, and each it calls designed does not yet."""
        trust, spec = read(TRUST), read(SPEC)
        self.check(problems_committee_failure_modes(trust, spec), problems_committee_failure_modes(trust.replace("freeze each half (built)", "freeze each half"), spec))

    def test_rfp021_vs5_user_and_developer_docs_state_trust_model(self):
        """The user document (USERS.md §1) and the developer document (LIGHT-CLIENT-SPEC.md's trust
        model) each state the sync committee's two thirds of 512 (the code's numbers), the
        checkpoint, and that an off-chain participant can only delay, never forge or redirect."""
        users, spec = read(USERS), read(SPEC)
        dev = section(spec, r"^The trust model in short")
        self.assertIsNotNone(dev, f"{SPEC} has no trust-model section")
        self.assertEqual(problems_trust_model_statements(section(users, r"^1\. What you trust"), USERS), [])
        self.check(problems_trust_model_statements(dev, SPEC), problems_trust_model_statements(dev.replace("checkpoint", "start"), SPEC))


if __name__ == "__main__":
    unittest.main()
