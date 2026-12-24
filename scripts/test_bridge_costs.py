#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Tests of RFP-022's performance figures (P1, P2, P3, P5, P6, P7) against their records (stdlib, offline).

    python3 -I -B scripts/test_bridge_costs.py [-v]

RFP-022 Reliability 11 asks for a test of every hard requirement. The performance rows ask for documented
figures, so each test reads the figures the documents give (DESIGN.md, docs/REQUIREMENTS.md, docs/rfp/*.md,
proposal/FORM.md and its copies, the research notes) and checks each one against the record it comes from.
Records come in three kinds:

- raw records, written by the tools: sequencer send logs (balances and fee state before and after), executor
  measure logs, `guard` lines, dry-run output, the Sepolia RPC fetch and anvil replays in `research/gas-replay/`,
  forge broadcast receipts in `vault/broadcast/`, the saved RPC answers in `docs/evidence-answers/`; and the code
  (`BridgeVault.sol`, `L1SigGate.sol`, the LEZ bridge program's `lib.rs`, `delay.rs`, `plan.rs`, the follower's
  `codec.rs`, `lc-handoff.sh`, the attester's `root-attester.py`);
- hand records, written from a run: `public-demo/prove/receipts/*/README.md`, the parallel catch-up README, the
  research notes, `vault/DEPLOYMENTS.md`, `public-demo/RUNBOOK.md` (not published). Where a hand record holds enough to check
  itself (cycles, wire bytes and the fee at base fees 8/8; a tx hash and block against a saved receipt), it is
  checked that way;
- no record: a figure no file in the tree records. It is checked against the document it is copied from, and
  listed in NO_RECORD below.

Each check is a function that takes a `Check`, finds each figure by its section (a heading) and row (a line), and
compares it. A test runs the check on the tree and asserts no problem. Then, for every figure the check compared,
it changes that one figure by one unit at its stated precision in an in-memory copy of its document and asserts
that the check names it. So every figure a test compares is shown to be checked. For the sections written for P5
and P7 (DESIGN §6.1b, §6.2a), the tests also assert that every number in them is a figure the check compares.

Rounded figures are compared at their stated precision: the decimals shown, or, for a whole number written as an
approximation ("about 900,000", "about 11 minutes", "243 s"), its trailing zeros (900,000 to the 100,000; 11 and
243 to the unit). Rounding is half up.

The test names follow `test_rfp022_p<n>_<what>`; `docs/rfp/TESTS.md` cites them. What the documents do not give,
and so no test can check, is said in each test's docstring. P4 (proving on a mid-range laptop and on the lowest
specification) needs new runs and has no test here.
"""

import functools
import json
import re
import sys
import unittest
from decimal import ROUND_HALF_UP, Decimal
from pathlib import Path

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parent.parent

# Documents (their figures are checked; the self-checks edit them in memory).
DESIGN = "DESIGN.md"
REQUIREMENTS = "docs/REQUIREMENTS.md"
USERS = "docs/rfp/USERS.md"
OPERATORS = "docs/rfp/OPERATORS.md"
COMMITTED = "docs/rfp/COMMITTED-AMOUNTS.md"
FORM = "proposal/FORM.md"
PROPOSAL_COPIES = (
    "proposal/FORM.md",
    "proposal/FORM-short.md",
    "proposal/paste/07-technical-approach.md",
    "proposal/paste/PREVIEW.md",
    "proposal/paste-short/07-technical-approach.md",
    "proposal/paste-short/PREVIEW.md",
)
# Hand records (also documents: their figures are compared, and edited by the self-checks).
CLAIM_NOTE = "research/attested-claim-sepolia.md"
GAS_NOTE = "research/gas-sepolia-vs-local.md"
POL_NOTE = "research/spike-pol-cycles.md"
L1_NOTE = "research/lez-and-l1-provability.md"
DEPLOYMENTS = "vault/DEPLOYMENTS.md"
RUNBOOK = "public-demo/RUNBOOK.md"
RECEIPTS = "public-demo/prove/receipts"
CATCHUP = "public-demo/prove/parallel-catchup-20261117/README.md"

# Raw records.
RUN1 = "public-demo/prove/run1-20261114"
RUN2 = "public-demo/prove/run2-20261114"
PUBLIC_UPDATE = "public-demo/prove/public-update-20261117"
HANDOFF_RUN = "public-demo/prove/public-handoff-20261117"
V2_PRIVATE_CLAIM = "modules/fixtures/source/out-private-claim.log"
V2_CLAIM_DRY = "modules/lez_bridge/rust-lib/testdata/cli/claim-dry-leaf1.txt"
STANDIN_PUBLIC = "public-demo/claim-p2-public-20261113.txt"
STANDIN_PUBLIC_RC3 = "public-demo/claim-p2-public-rc3-20261113.txt"
LC_INPUTS = "docs/lc-costs-data/inputs.json"
REPLAY = "research/gas-replay"
BROADCAST = "vault/broadcast/SepoliaDeploy.s.sol/11155111"
ANSWERS = "docs/evidence-answers/answers.json"
SEND_LOGS = "public-demo/prove"

# Code.
VAULT = "vault/src/BridgeVault.sol"
TREE = "vault/src/Sha256IncrementalTree.sol"
DELAY = "modules/lez_bridge/rust-lib/src/delay.rs"
PLAN = "modules/lez_bridge/rust-lib/src/plan.rs"
BRIDGE_APP_SRC = "modules/lez_bridge/rust-lib/src"
CODEC = "lez-bridge/attest/follower/src/codec.rs"
LC_HANDOFF = "public-demo/prove/lc-handoff.sh"
ATTESTER = "public-demo/attester/root-attester.py"
L1SIG_GATE = "vault/src/L1SigGate.sol"
BRIDGE_PROGRAM = "lez-bridge/bridge/src/lib.rs"
LC_COSTS = "docs/LC-COSTS.md"

# Figures that no file in the tree records: each is checked only against the document it is copied from.
NO_RECORD = (
    "P1: no breakdown of a claim's cycles by component (storage proof, header check, AssertAnchor, mint) exists "
    "anywhere; only totals.",
    "P1: the rc1 claim figures (390,756 / 365,838 / 150,889 cycles, 80,937 public part; v1 private 666.2 s, "
    "9,374 MB) rest on research/attested-claim-sepolia.md; its run logs (run/sepolia*/) are not in the tree.",
    "P1: no attested claim was measured on LEZ v0.4.1; the 10M cap in force on v0.4.1 is stated by DESIGN.md "
    "§9.3d, the recorded cap (send logs) is rc3's.",
    "P2: the rc1 light-client update, 7,074.7 s and 9,483 MB (DESIGN.md §9.0), and Init 9,105,915 have no log in "
    "the tree (run/attest1/ is not); Init is checked by its fee identity in the research note.",
    "P2: no RFP-022 document gives the amortised per-deposit cost of light-client tracking.",
    "P3: the ETH-deposit, update and release rows of DESIGN.md §6.2 rest on research/gas-sepolia-vs-local.md §3a "
    "only (its raw bc-*.json were not kept).",
    "P3: the v4 update and release gas (899,746, 671,254, 447,552) and the catch-up updates' (287,528, 287,504) "
    "are in hand records only; the saved receipts in docs/evidence-answers/ carry status and block, not gasUsed.",
    "P3: the Groth16 estimateGas figures (250,376, 250,164, 256,164, 26,640 intrinsic) have no saved output.",
    "P3/P7: option (B)'s saving (about 108k, DESIGN.md §6.2 and research §4) and 'together about 205k' have no "
    "written derivation; (B) is checked as a copy only, 205k not at all.",
    "P5: DESIGN §6.1b marks as not measured: the deposit's and the release's Ethereum blocks, the attester's root "
    "transaction and the follower's update on our chain, the claim's LEZ block on our chain, the burn (and a private "
    "burn's proof), the LEZ finality wait on v4 to v8 (the tip the submitter or the signers pick), the outbound "
    "updater's schedule, the update's Sepolia block, the update proofs and wraps of v7's and v8's images, v8's release "
    "proof, a public claim's send on v5, and v7's vault delay. Its totals add stage records from different runs and "
    "machines at the scripts' default intervals; no timed run from end to end exists.",
    "P5: 'on v5 every two to three hours' (docs/rfp/USERS.md) cites docs/OPS-V5-V6.md, on another branch.",
    "P6: no CPU time is recorded for any off-chain component (only thread and CPU counts); no peak RAM for the "
    "wrap (the runner's 15 GB is its size), the follower, the claim relay, the settlement service or the outbound "
    "updater's loop.",
    "P7: the projection (DESIGN §6.2a) is arithmetic from the code, not a measurement; the size of the token holding "
    "a claim writes, LEZ's per-account overhead and any LEZ storage price are not measured (docs/LC-COSTS.md P7 found "
    "no charge for state held).",
)


# --------------------------------------------------------------------------------------------- reading

# Records the public export (scripts/export-public.sh) holds back: a test that needs one skips, saying so, in a copy
# that lacks it, and runs in full where it is (this repository and its CI).
def needs_held_back(*rels):
    missing = [r for r in rels if not (ROOT / r).exists()]
    return unittest.skipIf(bool(missing), f"not in this copy (the public export holds back {', '.join(missing)})")


@functools.lru_cache(maxsize=None)
def read(rel):
    return (ROOT / rel).read_text(encoding="utf-8")


@functools.lru_cache(maxsize=None)
def load(rel):
    return json.loads(read(rel))


def record(rel, pattern, flags=0):
    """The groups of the one match of `pattern` in a record. Records do not change in a test, so a pattern
    that does not match exactly once is an error in this script, not a problem in a document."""
    ms = list(re.finditer(pattern, read(rel), flags))
    if len(ms) != 1:
        raise AssertionError(f"record {rel}: {pattern!r} matched {len(ms)} times, not once")
    return ms[0].groups()


def num(s):
    """A number written in a document or a record (thousands commas, a Unicode minus)."""
    return Decimal(s.replace(",", "").replace("\u2212", "-"))


def show(v):
    return f"{v:,}" if isinstance(v, int) else str(v)


HEADING = re.compile(r"^(#{1,6}) +(.+?)\s*$")


def section_span(text, heading):
    """Offsets of the section under the one heading that starts with `heading`, up to the next heading of the
    same or a higher level (headings inside code fences do not count)."""
    heads, pos, fence = [], 0, False
    for line in text.splitlines(keepends=True):
        if line.lstrip().startswith("```"):
            fence = not fence
        elif not fence:
            m = HEADING.match(line)
            if m:
                heads.append((pos, len(m.group(1)), m.group(2)))
        pos += len(line)
    hits = [h for h in heads if h[2].startswith(heading)]
    if len(hits) != 1:
        raise LookupError(f"a heading starting {heading!r} is there {len(hits)} times, not once")
    start, level, _ = hits[0]
    end = next((o for o, lvl, _ in heads if o > start and lvl <= level), len(text))
    return start, end


def row_span(text, lo, hi, row):
    """Offsets of the one line between `lo` and `hi` that matches `row`."""
    hits, pos = [], lo
    for line in text[lo:hi].splitlines(keepends=True):
        if re.search(row, line):
            hits.append((pos, pos + len(line)))
        pos += len(line)
    if len(hits) != 1:
        raise LookupError(f"a row matching {row!r} is there {len(hits)} times, not once")
    return hits[0]


# --------------------------------------------------------------------------------------------- checking

def agrees(text, value, rounded):
    """Whether the figure `text` states `value` at its precision."""
    d = num(text)
    v = Decimal(str(value))
    if "." in text:
        q = Decimal(1).scaleb(-len(text.split(".")[1]))
    elif rounded:
        digits = text.replace(",", "").lstrip("-\u2212")
        zeros = len(digits) - len(digits.rstrip("0")) if digits.strip("0") else 0
        q = Decimal(1).scaleb(zeros)
    else:
        return v == d
    return v.quantize(q, rounding=ROUND_HALF_UP) == d


def changed_by_one_unit(text, rounded):
    """`text` with its last significant digit (the last digit, or for a rounded whole number its last non-zero
    digit) moved by one, so it no longer states the same value at its precision."""
    idx = [i for i, ch in enumerate(text) if ch.isdigit()]
    if rounded and "." not in text:
        idx = [i for i in idx if text[i] != "0"] or idx
    i = idx[-1]
    d = int(text[i])
    return text[:i] + str(d - 1 if d == 9 else d + 1) + text[i + 1:]


class Fig:
    """A figure in a document: where it is, its text and how a self-check changes it."""

    __slots__ = ("label", "rel", "start", "end", "text", "mutation")

    def __init__(self, label, rel, start, end, text):
        self.label, self.rel, self.start, self.end, self.text = label, rel, start, end, text
        self.mutation = None

    def value(self):
        return num(self.text)


class Check:
    """Finds figures in documents (read through `doc`, which a self-check replaces) and collects problems."""

    def __init__(self, doc=read):
        self.doc = doc
        self.problems = []
        self.figures = []

    def problem(self, message):
        self.problems.append(message)

    def find(self, rel, heading, row, pattern, label, names, flags=0):
        """A dict name -> Fig for the groups of `pattern`, matched once in the row (the one line matching `row`,
        or the whole section when `row` is None) of the section under `heading` (or the whole file). None, with
        a problem, when the figure is not there once."""
        text = self.doc(rel)
        names = names.split()
        missing = "; ".join(f"{label}: {n}" for n in names)
        try:
            lo, hi = section_span(text, heading) if heading else (0, len(text))
            if row is not None:
                lo, hi = row_span(text, lo, hi, row)
        except LookupError as e:
            self.problem(f"{missing}: {rel}: {e}")
            return None
        ms = list(re.finditer(pattern, text[lo:hi], flags))
        if len(ms) != 1:
            self.problem(f"{missing}: {rel}: {pattern!r} is there {len(ms)} times, not once")
            return None
        m = ms[0]
        if len(names) != len(m.groups()):
            raise AssertionError(f"{label}: {len(names)} names for {len(m.groups())} groups")
        return {n: Fig(f"{label}: {n}", rel, lo + m.start(i + 1), lo + m.end(i + 1), m.group(i + 1))
                for i, n in enumerate(names)}

    def find_all(self, rel, heading, pattern, label, names, key, flags=0):
        """A dict key -> {name: Fig} for every match of `pattern` in the section (one per table row), keyed by
        the group named `key`."""
        text = self.doc(rel)
        try:
            lo, hi = section_span(text, heading) if heading else (0, len(text))
        except LookupError as e:
            self.problem(f"{label}: {rel}: {e}")
            return {}
        names = names.split()
        out = {}
        for m in re.finditer(pattern, text[lo:hi], flags):
            figs = {n: Fig(f"{label} {m.group(names.index(key) + 1)}: {n}", rel, lo + m.start(i + 1),
                           lo + m.end(i + 1), m.group(i + 1)) for i, n in enumerate(names)}
            out[figs[key].text] = figs
        if not out:
            self.problem(f"{label}: {rel}: no row matches {pattern!r}")
        return out

    def same(self, fig, value, source, rounded=False):
        """The figure states `value`, which `source` gives, at the figure's precision."""
        if fig is None:
            return
        if fig.mutation is None:
            fig.mutation = changed_by_one_unit(fig.text, rounded)
        self.figures.append(fig)
        if value is None:
            self.problem(f"{fig.label}: {fig.rel} says {fig.text}; {source} has no value")
        elif not agrees(fig.text, value, rounded):
            self.problem(f"{fig.label}: {fig.rel} says {fig.text}; {source} gives {show(value)}")

    def same_doc(self, fig, other, rounded=False):
        """Two documents give the same figure (`other` is the one it is copied from)."""
        if fig is None or other is None:
            return
        if other.mutation is None:
            other.mutation = changed_by_one_unit(other.text, False)
        self.figures.append(other)
        self.same(fig, other.value(), f"{other.label} ({other.rel})", rounded)

    def text_is(self, fig, expected, source, mutation):
        """The figure's text is `expected` (a name, a hash prefix, a word)."""
        if fig is None:
            return
        fig.mutation = mutation
        self.figures.append(fig)
        if fig.text != expected:
            self.problem(f"{fig.label}: {fig.rel} says {fig.text!r}; {source} gives {expected!r}")

    def used(self, *figs):
        """Figures compared by `holds` checks (each problem names them)."""
        for fig in figs:
            if fig is not None:
                if fig.mutation is None:
                    fig.mutation = changed_by_one_unit(fig.text, False)
                self.figures.append(fig)

    def holds(self, ok, label, message):
        if not ok:
            self.problem(f"{label}: {message}")


def run_check(fn, doc=read):
    c = Check(doc)
    fn(c)
    return c


def edited(fig):
    """A document reader with `fig` replaced by its mutation, in memory."""
    text = read(fig.rel)
    if text[fig.start:fig.end] != fig.text:
        raise AssertionError(f"{fig.label}: offsets do not hold {fig.text!r}")
    copy = text[:fig.start] + fig.mutation + text[fig.end:]
    return lambda rel: copy if rel == fig.rel else read(rel)


# --------------------------------------------------------------------------------------------- records

@functools.lru_cache(maxsize=None)
def base_fees():
    """(exec, stor) base fees: every dry run and send log in the tree that records them gives the same pair."""
    pairs = set()
    for rel in (f"{RUN1}/out-preflight.log", f"{RUN2}/out-preflight-public.log", f"{RUN2}/out-preflight-claim.log",
                V2_CLAIM_DRY, STANDIN_PUBLIC, STANDIN_PUBLIC_RC3):
        pairs.add(tuple(int(x) for x in record(rel, r"base fees:\s+exec (\d+) / stor (\d+)")))
    if len(pairs) != 1:
        raise AssertionError(f"dry runs record different base fees: {pairs}")
    return pairs.pop()


def public_fee(cycles, wire_bytes):
    ex, st = base_fees()
    return ex * int(cycles) + st * int(wire_bytes)


def private_fee(public_cycles):
    """A private transaction's fee at the base fees: the public part plus LEZ's fixed private charges."""
    lez = load(LC_INPUTS)["lez"]
    ex, st = base_fees()
    return (ex * (int(public_cycles) + lez["private_verify_gas"]["v"])
            + st * (lez["private_proof_bytes"]["v"] + lez["private_pad_bytes"]["v"]))


@functools.lru_cache(maxsize=None)
def recorded_cap():
    """LEZ's per-transaction execution cap: `max_gas_exec` in every sequencer fee state the send logs recorded,
    and the same in docs/lc-costs-data/inputs.json."""
    caps = set()
    for p in sorted((ROOT / SEND_LOGS).rglob("send*.log")):
        caps.update(int(x) for x in re.findall(r'"max_gas_exec":(\d+)', p.read_text(encoding="utf-8")))
    if len(caps) != 1:
        raise AssertionError(f"send logs record caps {caps}")
    cap = caps.pop()
    if load(LC_INPUTS)["lez"]["max_gas_exec"]["v"] != cap:
        raise AssertionError("inputs.json max_gas_exec differs from the send logs")
    return cap


def dry_run(rel):
    """(metered cycles, wire bytes, fee at head) of a public dry run."""
    return tuple(int(x) for x in record(
        rel, r"metered cycles:\s+(\d+)\n\s+wire bytes:\s+(\d+)\n.*\n\s+fee at head:\s+(\d+)"))


def private_dry_run(rel):
    """(public cycles, fee at head) of a private dry run."""
    return tuple(int(x) for x in record(rel, r"public cycles:\s+(\d+)\n.*\n\s+fee at head:\s+(\d+)"))


def proved(rel):
    """(seconds, guard wall seconds, peak footprint MB) of a proved claim's log."""
    s, = record(rel, r"proved and submitted in ([\d.]+)s")
    w, fp = record(rel, r"guard: exit=0 wall=(\d+)s peak_footprint=(\d+)MB")
    return Decimal(s), int(w), int(fp)


def send_log(rel):
    """(balance drop, base fee exec, base fee stor, block) of a sequencer send log."""
    text = read(rel)
    bal = [int(x) for x in re.findall(r'balance \{"jsonrpc":"2.0","id":1,"result":(\d+)\}', text)]
    fees = re.findall(r'"base_fee_exec":(\d+),"base_fee_stor":(\d+)', text)
    block, = record(rel, r"applied in block (\d+)")
    if len(bal) != 2 or len(fees) != 2:
        raise AssertionError(f"{rel}: expected one balance and fee state before and after")
    return bal[0] - bal[1], int(fees[0][0]), int(fees[0][1]), int(block)


def wire_bytes(txlen_rel, log_name):
    b, = record(txlen_rel, re.escape(log_name) + r" \w+ block \d+ wire bytes (\d+)")
    return int(b)


def whole_transaction(rel, nth=0):
    found = re.findall(r"\*\*whole transaction\*\* \| \*\*(\d+)\*\*", read(rel))
    return int(found[nth])


@functools.lru_cache(maxsize=None)
def broadcast_receipts():
    """tx hash -> (gasUsed, block, status) from forge's broadcast records of the v1 and v2 deploys."""
    out = {}
    for p in sorted((ROOT / BROADCAST).glob("*.json")):
        for r in json.loads(p.read_text(encoding="utf-8")).get("receipts", []):
            got = (int(r["gasUsed"], 16), int(r["blockNumber"], 16), int(r["status"], 16))
            h = r["transactionHash"].lower()
            if out.setdefault(h, got) != got:
                raise AssertionError(f"broadcast records disagree on {h}")
    return out


@functools.lru_cache(maxsize=None)
def saved_receipts():
    """tx hash -> saved answer of `eth_getTransactionReceipt` (status, block; no gasUsed)."""
    out = {}
    for k, v in load(ANSWERS)["answers"].items():
        m = re.fullmatch(r'sepolia eth_getTransactionReceipt \["(0x[0-9a-f]{64})"\]', k)
        if m:
            out[m.group(1)] = v["answer"]
    return out


@functools.lru_cache(maxsize=None)
def rpc_txs():
    """name -> the Sepolia transaction and receipt fields fetched by research/gas-replay/fetch.py."""
    return {e["name"]: e for e in load(f"{REPLAY}/txs.json")}


@functools.lru_cache(maxsize=None)
def replay(fork):
    """name -> replayed receipt (sepoliaGas, localGas, storage diff) under `fork` (osaka or amsterdam)."""
    return {e["name"]: e for e in load(f"{REPLAY}/out-{fork}.json")}


def deposits(fork, caps):
    """Gas of deposits 0..299 in the GasMeasure run under `fork`, caps on (True) or off."""
    return load(f"{REPLAY}/deps-{fork}-{'true' if caps else 'false'}.json")["dep"]


def strip_comments(src):
    src = re.sub(r"/\*.*?\*/", "", src, flags=re.S)
    return re.sub(r"//[^\n]*", "", src)


def body_at(src, pos):
    """The body of the function whose name ends at `pos` (None for a declaration without one)."""
    brace, semi = src.find("{", pos), src.find(";", pos)
    if brace < 0 or (0 <= semi < brace):
        return None
    i = brace
    depth = 0
    for j in range(i, len(src)):
        depth += {"{": 1, "}": -1}.get(src[j], 0)
        if depth == 0:
            return src[i:j + 1]
    raise AssertionError("unbalanced braces")


def function_body(src, name):
    ms = list(re.finditer(r"\bfunction " + re.escape(name) + r"\s*\(", src))
    if len(ms) != 1:
        raise AssertionError(f"function {name} found {len(ms)} times")
    return body_at(src, ms[0].end())


@functools.lru_cache(maxsize=None)
def vault_growth():
    """Per operation, the vault's keyed mappings it writes under a key new to that operation (a commitment, a
    root, a nullifier): the storage that grows with use. Mappings keyed by token, denomination or level are
    bounded and not counted."""
    src = strip_comments(read(VAULT))
    grows = set(re.findall(r"^\s*mapping\(bytes32 => \w+\) (?:public|internal|private) (\w+);", src, re.M))

    def writes(*names):
        body = "".join(function_body(src, n) for n in names)
        return tuple(sorted({m for m in re.findall(r"\b(\w+)\[[^\]]+\]\s*=(?!=)", body) if m in grows}))

    callers = []
    for m in re.finditer(r"\bfunction (\w+)\s*\(", src):
        body = body_at(src, m.end())
        if m.group(1) != "_recordDeposit" and body and "_recordDeposit(" in body:
            callers.append(m.group(1))
    return {
        "deposit": writes("_recordDeposit", *callers),
        "update": writes("update"),
        "release": writes("release"),
        "reclaim": writes("reclaim"),
    }


def tree_depth():
    d, = record(TREE, r"uint256 internal constant DEPTH = (\d+);")
    return int(d)


def rust_const(rel, name):
    """A `u64` constant written as a literal or a product of literals (`24 * 3_600`)."""
    v, = record(rel, r"pub const " + re.escape(name) + r": u64 = ([\d_ *]+);")
    out = 1
    for factor in v.split("*"):
        out *= int(factor.strip().replace("_", ""))
    return out


def readme(name):
    return f"{RECEIPTS}/{name}/README.md"


# --------------------------------------------------------------------------------------------- P1

def p1_claim_cycles(c):
    """The claim's documented cycle counts equal their records."""
    # The research note is the hand record of the rc1 claims; each row with cycles, bytes and a fee is checked
    # by the fee identity (fee = 8 x cycles + 8 x wire bytes, the base fees every dry run in the tree records).
    v2 = c.find(CLAIM_NOTE, "Gas (", r"^\| \*\*Attested public claim\*\*",
                r"\*\*([\d,]+)\*\* \(([\d,]+) bytes, fee ([\d,]+) = P2's balance drop\) \| ([\d,]+) \|",
                "research v2 attested claim", "v2_cycles v2_bytes v2_fee v1_cycles")
    v1 = c.find(CLAIM_NOTE, "2. Gas (", r"^\| \*\*Attested claim, public claimer P\*\*",
                r"\*\*([\d,]+)\*\* \| \*\*([\d,]+)\*\* \| \*\*([\d,]+)\*\*", "research v1 attested claim",
                "cycles bytes fee")
    standin = c.find(CLAIM_NOTE, "2. Gas (", r"^\| Stand-in claim, public claimer",
                     r"^\| [^|]+ \| ([\d,]+) \| ([\d,]+) \| ([\d,]+) \|", "research stand-in claim",
                     "cycles bytes fee")
    v1_private = c.find(CLAIM_NOTE, "2. Gas (", r"^\| Attested claim, private claimer V: public part only",
                        r"\| ([\d,]+) \| — \| reserve ([\d,]+) \|", "research v1 private claim", "cycles reserve")
    private_part = c.find(CLAIM_NOTE, "Gas (", r"^\| Private claim, public part \(dry run\)",
                          r"\| ([\d,]+) \| ([\d,]+) \|$", "research private claim public part", "v2 v1")
    for row, src in ((v2, "v2_"), (v1, ""), (standin, "")):
        if row:
            c.same(row[src + "fee"], public_fee(row[src + "cycles"].value(), row[src + "bytes"].value()),
                   f"the fee identity at base fees {base_fees()} on its own cycles and bytes")
    if v1_private:
        c.same(v1_private["reserve"], private_fee(v1_private["cycles"].value()),
               "the private fee identity (inputs.json private_verify_gas, proof and pad bytes) on its cycles")
    if v2 and v1:
        c.same_doc(v2["v1_cycles"], v1["cycles"])
    dry_cycles, dry_fee = private_dry_run(V2_CLAIM_DRY)
    if private_part:
        c.same(private_part["v2"], dry_cycles, V2_CLAIM_DRY)
        c.same_doc(private_part["v1"], v1_private and v1_private["cycles"])
    if dry_fee != private_fee(dry_cycles):
        c.problem(f"{V2_CLAIM_DRY}: fee at head {dry_fee} is not the private fee of {dry_cycles}")

    # Arithmetic the note states.
    if v1 and standin:
        r = c.find(CLAIM_NOTE, "2. Gas (", r"^- \*\*The attested public claim costs",
                   r"costs ([\d.]+)× the stand-in claim in cycles \(\+([\d,]+)\) and ([\d.]+)× in bytes",
                   "research v1 vs stand-in", "ratio difference byte_ratio")
        if r:
            c.same(r["ratio"], v1["cycles"].value() / standin["cycles"].value(), "365,838 / 150,889 (its table)")
            c.same(r["difference"], v1["cycles"].value() - standin["cycles"].value(), "its table")
            c.same(r["byte_ratio"], v1["bytes"].value() / standin["bytes"].value(), "7,253 / 1,893 (its table)")
    if v2 and v1:
        r = c.find(CLAIM_NOTE, "v2 (current", r"^The v2 claim costs", r"costs ([\d,]+) cycles \(\+([\d.]+)%\)",
                   "research v2 vs v1", "difference percent")
        if r:
            d = v2["v2_cycles"].value() - v1["cycles"].value()
            c.same(r["difference"], d, "its table")
            c.same(r["percent"], d * 100 / v1["cycles"].value(), "its table")

    # DESIGN §3.3: the run table and the comparison.
    t1 = c.find(DESIGN, "3.3 ", r"^\| v1 \(pre-fix\) \| public P \|", r"\| ([\d,]+) cycles \|",
                "DESIGN §3.3 v1 public claim", "cycles")
    t2 = c.find(DESIGN, "3.3 ", r"^\| v2 \(fixed\) \| public P2 \|", r"\| ([\d,]+) cycles \(([\d,]+) bytes\) \|",
                "DESIGN §3.3 v2 public claim", "cycles bytes")
    if t1 and v1:
        c.same_doc(t1["cycles"], v1["cycles"])
    if t2 and v2:
        c.same_doc(t2["cycles"], v2["v2_cycles"])
        c.same_doc(t2["bytes"], v2["v2_bytes"])
    cmp1 = c.find(DESIGN, "3.3 ", r"costs [\d.]+× a stand-in claim",
                  r"costs ([\d.]+)× a stand-in claim in cycles \(([\d,]+)\) and ([\d.]+)× in bytes",
                  "DESIGN §3.3 attested vs stand-in", "ratio standin byte_ratio")
    if cmp1 and v1 and standin:
        c.same(cmp1["ratio"], v1["cycles"].value() / standin["cycles"].value(), "research v1 table")
        c.same_doc(cmp1["standin"], standin["cycles"])
        c.same(cmp1["byte_ratio"], v1["bytes"].value() / standin["bytes"].value(), "research v1 table")
    cmp2 = c.find(DESIGN, "3.3 ", r"v2 is [\d,]+ cycles", r"v2 is ([\d,]+) cycles \(\+([\d.]+)%\) above v1",
                  "DESIGN §3.3 v2 vs v1", "difference percent")
    if cmp2 and v1 and v2:
        d = v2["v2_cycles"].value() - v1["cycles"].value()
        c.same(cmp2["difference"], d, "390,756 − 365,838 (research)")
        c.same(cmp2["percent"], d * 100 / v1["cycles"].value(), "research")

    # Raw dry runs: rc3 demo-chain private claim (§3.3a), rc3 public attested claim (§9.0a).
    pub_cycles, pub_bytes, pub_fee = dry_run(f"{RUN2}/out-preflight-public.log")
    if pub_fee != public_fee(pub_cycles, pub_bytes):
        c.problem(f"{RUN2}/out-preflight-public.log: fee at head is not the fee identity")
    run1_cycles, run1_fee = private_dry_run(f"{RUN1}/out-preflight.log")
    f = c.find(DESIGN, "3.3a ", r"^- \*\*Proof:\*\*", r"The dry run before it: ([\d,]+) public cycles, fee at head ([\d,]+)",
               "DESIGN §3.3a dry run", "cycles fee")
    if f:
        c.same(f["cycles"], run1_cycles, f"{RUN1}/out-preflight.log")
        c.same(f["fee"], run1_fee, f"{RUN1}/out-preflight.log")
        if run1_fee != private_fee(run1_cycles):
            c.problem(f"{RUN1}/out-preflight.log: fee at head is not the private fee identity")
    f = c.find(DESIGN, "9.0a ", r"^\| \*\*Public attested claim\*\*", r"; ([\d,]+) metered cycles in its dry run",
               "DESIGN §9.0a public claim", "cycles")
    if f:
        c.same(f["cycles"], pub_cycles, f"{RUN2}/out-preflight-public.log")

    # The requirement rows and the proposal.
    p1 = c.find(DESIGN, "12.1 ", r"^\| P1 \|",
                r"Attested public claim ([\d,]+) cycles \(v2\); private public part ([\d,]+); stand-in ([\d,]+) \(§3\.3\)",
                "DESIGN §12.1 P1", "attested private_part standin")
    if p1:
        c.same_doc(p1["attested"], v2 and v2["v2_cycles"])
        c.same(p1["private_part"], dry_cycles, V2_CLAIM_DRY)
        c.same_doc(p1["standin"], standin and standin["cycles"])
    r = c.find(REQUIREMENTS, None, r"^\| P1 \| claim and mint", r"LOC ([\d,]+) cycles", "REQUIREMENTS P1", "cycles")
    if r:
        c.same_doc(r["cycles"], v2 and v2["v2_cycles"])
    # COMMITTED-AMOUNTS §7 speaks of "today's private claim proof" (rc3 Run 2), so its public part is that run's.
    rc3_part, rc3_fee = private_dry_run(f"{RUN2}/out-preflight-claim.log")
    f = c.find(COMMITTED, "7. Cost estimate", None, r"its public part is ([\d,]+) cycles",
               "COMMITTED-AMOUNTS §7 claim public part", "cycles")
    if f:
        c.same(f["cycles"], rc3_part, f"{RUN2}/out-preflight-claim.log (the rc3 claim's dry run)")
    if rc3_fee != private_fee(rc3_part):
        c.problem(f"{RUN2}/out-preflight-claim.log: fee at head is not the private fee identity")
    for rel in PROPOSAL_COPIES:
        f = c.find(rel, None, r"^\| A public attested claim \(storage-slot proof and mint\) \|",
                   r"\| ([\d,]+) \| \w+ \|", f"{rel} attested claim row", "cycles")
        if f:
            c.same_doc(f["cycles"], v2 and v2["v2_cycles"])


def p1_budget(c):
    """Every recorded claim fits under the recorded per-transaction cap, and the documents state that cap."""
    cap = recorded_cap()
    src = "max_gas_exec in every sequencer send log (and inputs.json)"
    f = c.find(DESIGN, "9.2 ", None, r"`MAX_GAS_EXEC = 2 \* TARGET_GAS_EXEC = ([\d,]+)`", "DESIGN §9.2 cap", "cap")
    c.same(f and f["cap"], cap, src)
    f = c.find(DESIGN, "9.3d ", None, r"the public execution cap stays \*\*([\d,]+) user cycles\*\* per transaction",
               "DESIGN §9.3d cap", "cap")
    c.same(f and f["cap"], cap, src)
    f = c.find(DESIGN, "9.0 ", r"^\| `Init`: Sepolia instance", r"cycles of the (\d+)M cap", "DESIGN §9.0 cap", "cap")
    c.same(f and f["cap"], Decimal(cap) / 10**6, src)
    f = c.find(CLAIM_NOTE, "2. Gas (", None, r"^### 2\. Gas \(metered cycles, LEZ cap ([\d,]+) per transaction\)",
               "research v1 gas heading cap", "cap", re.M)
    c.same(f and f["cap"], cap, src)
    f = c.find(CLAIM_NOTE, "2. Gas (", r"^- All of these fit far under", r"under the (\d+)M cap",
               "research all-fit cap", "cap")
    c.same(f and f["cap"], Decimal(cap) / 10**6, src)

    # Recorded claims (raw records) under the cap, declared gas included.
    recorded = {
        f"{RUN2}/out-preflight-public.log metered": dry_run(f"{RUN2}/out-preflight-public.log")[0],
        f"{RUN2}/out-preflight-public.log declared": int(record(f"{RUN2}/out-preflight-public.log",
                                                                r"declared gas:\s+(\d+)")[0]),
        f"{RUN2}/out-preflight-claim.log public part": private_dry_run(f"{RUN2}/out-preflight-claim.log")[0],
        f"{RUN1}/out-preflight.log public part": private_dry_run(f"{RUN1}/out-preflight.log")[0],
        f"{V2_CLAIM_DRY} public part": private_dry_run(V2_CLAIM_DRY)[0],
        f"{STANDIN_PUBLIC} metered": dry_run(STANDIN_PUBLIC)[0],
        f"{STANDIN_PUBLIC_RC3} metered": dry_run(STANDIN_PUBLIC_RC3)[0],
    }
    for what, v in recorded.items():
        c.holds(v < cap, what, f"{v:,} is not under the cap {cap:,}")
    # Documented claims: each under the cap, and the proposal's "fits" agrees.
    for rel, heading, row, pattern, label in (
        (CLAIM_NOTE, "Gas (", r"^\| \*\*Attested public claim\*\*", r"\*\*([\d,]+)\*\*", "research v2 attested claim"),
        (CLAIM_NOTE, "2. Gas (", r"^\| \*\*Attested claim, public claimer P\*\*",
         r"^\| \*\*Attested claim, public claimer P\*\* \| \*\*([\d,]+)\*\*", "research v1 attested claim"),
        (CLAIM_NOTE, "2. Gas (", r"^\| Stand-in claim", r"^\| [^|]+ \| ([\d,]+) \|", "research stand-in claim"),
    ):
        f = c.find(rel, heading, row, pattern, label + " (cap)", "cycles")
        if f:
            c.holds(f["cycles"].value() < cap, f["cycles"].label, f"{f['cycles'].text} is not under the cap")
    for rel in PROPOSAL_COPIES:
        f = c.find(rel, None, r"^\| A public attested claim \(storage-slot proof and mint\) \|",
                   r"\| ([\d,]+) \| (\w+) \|", f"{rel} attested claim state", "cycles state")
        if f:
            c.text_is(f["state"], "fits" if f["cycles"].value() < cap else "over", f"the cap {cap:,}", "over")


# --------------------------------------------------------------------------------------------- P2

def p2_public_update(c):
    """The public light-client update path: documented gas equals the executor logs and the chain's fees."""
    cap = recorded_cap()
    fixtures = f"{PUBLIC_UPDATE}/cycles-fixtures.txt"
    sep_sub, = record(fixtures, r"Sepolia finality update, same period \(509/512\): submitter's actor \(UpdatePublic\): user=(\d+)")
    main_whole = whole_transaction(fixtures, 1)
    sep_whole = whole_transaction(fixtures, 0)
    f = c.find(DESIGN, "9.3b ", r"^- \*\*Executor\*\*",
               r"509/512 \*\*([\d,]+)\*\* \(submitter ([\d,]+)\); mainnet fixture 507/512 \*\*([\d,]+)\*\*",
               "DESIGN §9.3b executor", "sepolia submitter mainnet")
    if f:
        c.same(f["sepolia"], sep_whole, fixtures)
        c.same(f["submitter"], int(sep_sub), fixtures)
        c.same(f["mainnet"], main_whole, fixtures)

    sends = {}
    for name, rel, txlen, measure in (
        ("update 1", f"{PUBLIC_UPDATE}/send-update1.log", f"{PUBLIC_UPDATE}/txlen.log", f"{PUBLIC_UPDATE}/measure-update1.log"),
        ("update 2", f"{PUBLIC_UPDATE}/send-update2.log", f"{PUBLIC_UPDATE}/txlen.log", f"{PUBLIC_UPDATE}/measure-update2.log"),
        ("Begin", f"{HANDOFF_RUN}/send-begin-p1415.log", f"{HANDOFF_RUN}/txlen.log", f"{HANDOFF_RUN}/measure-p1415.log"),
        ("Finish", f"{HANDOFF_RUN}/send-finish-p1415.log", f"{HANDOFF_RUN}/txlen.log", (f"{HANDOFF_RUN}/measure-p1415.log", 1)),
        ("rotation", f"{HANDOFF_RUN}/send-rot.log", f"{HANDOFF_RUN}/txlen.log", f"{HANDOFF_RUN}/measure-rot.log"),
        ("in-period", f"{HANDOFF_RUN}/send-fin2.log", f"{HANDOFF_RUN}/txlen.log", f"{HANDOFF_RUN}/measure-fin2.log"),
    ):
        drop, ex, st, block = send_log(rel)
        b = wire_bytes(txlen, rel.rsplit("/", 1)[1])
        m_rel, nth = measure if isinstance(measure, tuple) else (measure, 0)
        whole = whole_transaction(m_rel, nth)
        if drop != ex * whole + st * b:
            c.problem(f"{rel}: the balance drop {drop:,} is not {ex} x {whole:,} + {st} x {b:,}")
        sends[name] = dict(drop=drop, ex=ex, st=st, block=block, bytes=b, whole=whole)

    u1, u2 = sends["update 1"], sends["update 2"]
    f = c.find(DESIGN, "9.3b ", r"^- \*\*On the chain:\*\*",
               r"block (\d+), executor sum \*\*([\d,]+)\*\* user cycles \(([\d.]+)% of the (\d+)M cap\), fee ([\d,]+) "
               r"at base fees (\d+)/(\d+), which with the ([\d,]+) wire bytes",
               "DESIGN §9.3b update 1", "block cycles percent cap fee exec stor bytes")
    if f:
        c.same(f["block"], u1["block"], "send-update1.log")
        c.same(f["cycles"], u1["whole"], "measure-update1.log")
        c.same(f["percent"], Decimal(u1["whole"]) * 100 / cap, "measure-update1.log over the recorded cap")
        c.same(f["cap"], Decimal(cap) / 10**6, "the send logs' max_gas_exec")
        c.same(f["fee"], u1["drop"], "send-update1.log balance drop")
        c.same(f["exec"], u1["ex"], "send-update1.log fee state")
        c.same(f["stor"], u1["st"], "send-update1.log fee state")
        c.same(f["bytes"], u1["bytes"], "public-update txlen.log")
    f = c.find(DESIGN, "9.3b ", r"^- \*\*On the chain:\*\*",
               r"\(506/512, ([\d,]+)\) followed in block (\d+) .*exactly the executor's sum at ([\d,]+) wire bytes",
               "DESIGN §9.3b update 2", "cycles block bytes")
    if f:
        c.same(f["cycles"], u2["whole"], "measure-update2.log")
        c.same(f["block"], u2["block"], "send-update2.log")
        c.same(f["bytes"], u2["bytes"], "public-update txlen.log")
    f = c.find(DESIGN, "9.3c ", r"^- \*\*On the chain:\*\*",
               r"Begin \*\*([\d,]+)\*\* gas \(block (\d+)\) and Finish \*\*([\d,]+)\*\* \(block (\d+):.*"
               r"\*\*([\d,]+)\*\* \(block (\d+)\); `CloseJob`.*an in-period update \*\*([\d,]+)\*\* \(block (\d+)\)",
               "DESIGN §9.3c", "begin begin_block finish finish_block rotation rotation_block period period_block")
    if f:
        for k, name in (("begin", "Begin"), ("finish", "Finish"), ("rotation", "rotation"), ("period", "in-period")):
            c.same(f[k], sends[name]["whole"], f"the {name} measure log (= its fee)")
            c.same(f[k + "_block"], sends[name]["block"], f"the {name} send log")
    for rel in PROPOSAL_COPIES:
        f = c.find(rel, None, r"^\| Finality update, cheaper signature path",
                   r"\| ([\d,]+) \((?:a )?real Sepolia update, (\d+)/512 signers\); ([\d,]+) (?:on a recorded mainnet "
                   r"update \(|\(recorded mainnet update, )(\d+)/512\) \| fits: ([\d.]+)% and ([\d.]+)% of the cap",
                   f"{rel} public update row",
                   "real real_signers mainnet mainnet_signers real_percent mainnet_percent")
        if not f:
            continue
        signers, = record(f"{PUBLIC_UPDATE}/measure-update1.log", r"real update: (\d+)/512 signers")
        msigners, = record(fixtures, r"mainnet finality update, same period \(507/512\): (\d+)/512 signers")
        c.same(f["real"], u1["whole"], "measure-update1.log")
        c.same(f["real_signers"], int(signers), "measure-update1.log")
        c.same(f["mainnet"], main_whole, fixtures)
        c.same(f["mainnet_signers"], int(msigners), fixtures)
        c.same(f["real_percent"], Decimal(u1["whole"]) * 100 / cap, "measure-update1.log over the cap")
        c.same(f["mainnet_percent"], Decimal(main_whole) * 100 / cap, f"{fixtures} over the cap")


def p2_private_update_and_init(c):
    """The private light-client update and the instance's Init: documented figures equal their records."""
    upd_s, = record(f"{RUN2}/summary.txt", r"out-update\.log:proved and submitted in ([\d.]+)s")
    upd_wall, upd_fp = record(f"{RUN2}/summary.txt", r"proof 2, light-client update .*? wall=(\d+)s peak_footprint=(\d+)MB")
    claim_s, claim_wall, claim_fp = proved(f"{RUN2}/out-claim-private.log")
    src = f"{RUN2}/summary.txt"
    row = c.find(DESIGN, "9.0a ", r"^\| \*\*Finality update, real Sepolia data\*\*",
                 r"\*\*([\d,.]+) s\*\*, peak footprint \*\*([\d,]+) MB\*\* \(guard wall ([\d,]+) s\)",
                 "DESIGN §9.0a update", "seconds peak wall")
    if row:
        c.same(row["seconds"], Decimal(upd_s), src)
        c.same(row["peak"], int(upd_fp), src)
        c.same(row["wall"], int(upd_wall), src)
    rc1 = c.find(DESIGN, "9.0 ", r"^\| \*\*Finality update, real Sepolia data \(509/512\), PROVED",
                 r"\*\*([\d,.]+) s, peak footprint ([\d,]+) MB\*\* \(wall ([\d,]+) s\)", "DESIGN §9.0 rc1 update",
                 "seconds peak wall")
    # rc1 has no record in the tree: its figure in DESIGN §9.0 is the source the other copies are checked against.
    if rc1:
        c.holds(rc1["wall"].value() >= rc1["seconds"].value(), rc1["wall"].label, "the guard wall is shorter than the proof")
    v1_claim = c.find(CLAIM_NOTE, "v1 (superseded", r"`attested/out-private-claim\.log`",
                      r'"proved and submitted in ([\d.]+)s", "applied in block \d+", "guard: exit=0 wall=(\d+)s '
                      r'peak_footprint=(\d+)MB"', "research v1 private claim log", "seconds wall peak")
    v2_s, _, v2_fp = proved(V2_PRIVATE_CLAIM)
    cmp_ = c.find(DESIGN, "9.0a ", r"^- \*\*Compared with rc1",
                  r"update ([\d,.]+) s / ([\d,]+) MB against ([\d,.]+) s / ([\d,]+) MB; private claim ([\d.]+) s / "
                  r"([\d,]+) MB against ([\d.]+)–([\d.]+) s / ([\d,]+)–([\d,]+) MB", "DESIGN §9.0a vs rc1",
                  "rc3_s rc3_mb rc1_s rc1_mb claim_s claim_mb low_s high_s low_mb high_mb")
    if cmp_:
        c.same(cmp_["rc3_s"], Decimal(upd_s), src)
        c.same(cmp_["rc3_mb"], int(upd_fp), src)
        c.same_doc(cmp_["rc1_s"], rc1 and rc1["seconds"])
        c.same_doc(cmp_["rc1_mb"], rc1 and rc1["peak"])
        c.same(cmp_["claim_s"], claim_s, f"{RUN2}/out-claim-private.log")
        c.same(cmp_["claim_mb"], claim_fp, f"{RUN2}/out-claim-private.log")
        if v1_claim:
            c.same_doc(cmp_["low_s"], v1_claim["seconds"])
            c.same_doc(cmp_["low_mb"], v1_claim["peak"])
        c.same(cmp_["high_s"], v2_s, V2_PRIVATE_CLAIM)
        c.same(cmp_["high_mb"], v2_fp, V2_PRIVATE_CLAIM)

    # Init: the research note's v1 row is checked by its fee identity; DESIGN copies it.
    init = c.find(CLAIM_NOTE, "2. Gas (", r"^\| `attest init`, instance A \(public\)",
                  r"\| ([\d,]+) \| ([\d,]+) \| ([\d,]+) \|", "research v1 init", "cycles bytes fee")
    if init:
        c.same(init["fee"], public_fee(init["cycles"].value(), init["bytes"].value()), "the fee identity on its row")
    v2_init = c.find(CLAIM_NOTE, "Gas (", r"^\| `attest init` \|", r"\| ([\d,]+) \| ([\d,]+) \|",
                     "research v2 table init", "v2 v1")
    if v2_init and init:
        c.same_doc(v2_init["v1"], init["cycles"])
    f = c.find(DESIGN, "9.0 ", r"^\| `Init`: Sepolia instance", r"\| ([\d,]+) cycles of the", "DESIGN §9.0 Init", "cycles")
    c.same_doc(f and f["cycles"], init and init["cycles"])
    f = c.find(DESIGN, "9.0 ", r"^\| Instances A, B", r"`init` ([\d,]+) \(v2\)", "DESIGN §9.0 v2 init", "cycles")
    c.same_doc(f and f["cycles"], v2_init and v2_init["v2"])
    f = c.find(DESIGN, "9.2 ", r"^- \*\*`Init` follows the same pattern\*\*", r"It fits the public cap \(([\d.]+)M\)",
               "DESIGN §9.2 Init", "millions")
    if f and init:
        c.same(f["millions"], init["cycles"].value() / 10**6, "research v1 init")

    # The requirement row.
    p2 = c.find(DESIGN, "12.1 ", r"^\| P2 \|",
                r"`Init` ([\d.]+)M; update ([\d,.]+) s proof \(§9\.0\), ([\d,.]+) s on rc3 \(§9\.0a\)",
                "DESIGN §12.1 P2", "init rc1 rc3")
    if p2:
        if init:
            c.same(p2["init"], init["cycles"].value() / 10**6, "research v1 init")
        c.same_doc(p2["rc1"], rc1 and rc1["seconds"])
        c.same(p2["rc3"], Decimal(upd_s), src)


# --------------------------------------------------------------------------------------------- P3

def p3_receipts(c):
    """Gas paid on Sepolia: documented figures equal the receipts (raw where the tree has them)."""
    bc = broadcast_receipts()
    saved = saved_receipts()
    rpc = rpc_txs()

    # vault/DEPLOYMENTS.md's v1 and v2 tables against forge's broadcast receipts.
    tables = {}
    for vault, heading, pattern in (
        ("v1", "Sepolia DEMO vault v1", r"^\| (\d) \| [^|]+ \| [^|]+ \| \d+ \| `0x[0-9a-f]+` \| `(0x[0-9a-f]{64})` \| "
                                        r"(\d+) \| [\d:]+ \| ([\d,]+) \|$"),
        ("v2", "Sepolia DEMO vault v2", r"^\| (\d) \| [^|]+ \| [^|]+ \| \d+ \| `[^`]+` \| `(0x[0-9a-f]{64})` \| "
                                        r"(\d+) \| ([\d,]+) \|$"),
    ):
        rows = c.find_all(DEPLOYMENTS, heading, pattern, f"DEPLOYMENTS {vault} deposit", "n tx block gas", "n", re.M)
        tables[vault] = rows
        for n, r in rows.items():
            got = bc.get(r["tx"].text)
            if got is None:
                c.problem(f"{r['tx'].label}: no broadcast receipt for {r['tx'].text}")
                continue
            c.same(r["gas"], got[0], f"broadcast receipt {r['tx'].text[:10]}…")
            c.same(r["block"], got[1], f"broadcast receipt {r['tx'].text[:10]}…")
            c.holds(got[2] == 1, r["tx"].label, "the receipt's status is not success")
    creates = {}
    for vault, heading, row, tail in (
        ("v1", "Sepolia DEMO vault v1", r"^\| create BridgeVault \|", r" \| [\d:]+ \| ([\d,]+) \|"),
        ("v2", "Sepolia DEMO vault v2", r"^\| create BridgeVault v2 \|", r" \| ([\d,]+) \|"),
    ):
        f = c.find(DEPLOYMENTS, heading, row, r"`(0x[0-9a-f]{64})` \| (\d+)" + tail, f"DEPLOYMENTS {vault} create",
                   "tx block gas")
        if f:
            got = bc[f["tx"].text]
            c.same(f["gas"], got[0], f"broadcast receipt {f['tx'].text[:10]}…")
            c.same(f["block"], got[1], f"broadcast receipt {f['tx'].text[:10]}…")
            creates[vault] = got[0]

    def gas(vault, n):
        r = tables.get(vault, {}).get(str(n))
        return bc[r["tx"].text][0] if r and r["tx"].text in bc else None

    f = c.find(DESIGN, "6.2 ", r"^- \*\*The table below is for the v1 source\*\*",
               r"about ([\d,]+) gas more than v1's under the same rules \(deposit (\d): ([\d,]+) vs ([\d,]+); deposit "
               r"(\d): ([\d,]+) vs ([\d,]+);", "DESIGN §6.2 v2 vs v1 deposits",
               "about first first_v2 first_v1 second second_v2 second_v1")
    if f:
        for k in ("first", "second"):
            n = f[k].text
            c.same(f[k + "_v2"], gas("v2", n), f"the v2 deposit {n} broadcast receipt")
            c.same(f[k + "_v1"], gas("v1", n), f"the v1 deposit {n} broadcast receipt")
        for n in tables.get("v1", {}):
            if gas("v2", n) is not None:
                c.same(f["about"], gas("v2", n) - gas("v1", n), f"v2 − v1 deposit {n} (broadcast receipts)", rounded=True)
    f = c.find(DESIGN, "6.2 ", r"^\| Deploy BridgeVault \|", r"\| ([\d,]+) \(v2 on Sepolia: ([\d,]+)\) \|",
               "DESIGN §6.2 deploy on Sepolia", "v1 v2")
    if f:
        c.same(f["v1"], creates.get("v1"), "the v1 create broadcast receipt")
        c.same(f["v2"], creates.get("v2"), "the v2 create broadcast receipt")

    # research §3b against the RPC fetch and the Osaka replay.
    names = {"Create DemoUSDC": "createDemoUSDC", "Create BridgeVault": "createBridgeVault",
             "`registerToken` dUSDC": "registerToken_dUSDC", "`registerToken` ETH": "registerToken_ETH",
             "Deposit 1 (dUSDC)": "deposit1_dUSDC", "Deposit 2 (dUSDC)": "deposit2_dUSDC",
             "Deposit 3 (dUSDC)": "deposit3_dUSDC", "Deposit 4 (dUSDC)": "deposit4_dUSDC",
             "Deposit 5 (ETH)": "deposit5_ETH"}
    for label, name in names.items():
        f = c.find(GAS_NOTE, "3b. ", r"^\| " + re.escape(label) + r" \|",
                   r"\| `(0x[0-9a-f]+)…([0-9a-f]+)` \| ([\d,]+) \| ([\d,]+) \|$", f"research §3b {label}",
                   "prefix suffix gas osaka")
        if not f:
            continue
        tx = rpc[name]
        h = tx["hash"]
        pre, suf = f["prefix"].text, f["suffix"].text
        c.text_is(f["prefix"], h[:len(pre)], f"txs.json {name}", pre[:-1] + ("0" if pre[-1] != "0" else "1"))
        c.text_is(f["suffix"], h[-len(suf):], f"txs.json {name}", ("0" if suf[0] != "0" else "1") + suf[1:])
        c.same(f["gas"], tx["gasUsed"], f"txs.json {name} gasUsed")
        c.same(f["osaka"], replay("osaka")[name]["localGas"], f"out-osaka.json {name}")
    f = c.find(GAS_NOTE, "1. ", r"^- With `--hardfork amsterdam`",
               r"([\d,]+) for the vault, ([\d,]+) for DemoUSDC, ([\d,]+) for deposit 2", "research §1 Sepolia gas",
               "vault demo deposit2")
    if f:
        for k, name in (("vault", "createBridgeVault"), ("demo", "createDemoUSDC"), ("deposit2", "deposit2_dUSDC")):
            c.same(f[k], rpc[name]["gasUsed"], f"txs.json {name}")

    # The v4 round trip and the catch-up updates: hand records, their tx and block against saved receipts.
    hand = {}
    for name in ("v4-update-1", "v4-update-2", "v4-release-1"):
        f = c.find(readme(name), None, None, r"Sepolia block\s+(\d+),\s+tx\s+`(0x[0-9a-f]{64})`,\s+([\d,]+) gas",
                   f"{name} README", "block tx gas")
        if f:
            hand[name] = f
    for key, f in c.find_all(CATCHUP, None, r"block (\d+), tx `(0x[0-9a-f]{64})`, ([\d,]+) gas", "catch-up",
                             "block tx gas", "tx").items():
        hand["catch-up " + key] = f
    for name, f in hand.items():
        ans = saved.get(f["tx"].text)
        if ans is None:
            c.problem(f"{f['tx'].label}: no saved receipt for {f['tx'].text}")
            continue
        c.same(f["block"], ans["block"], f"the saved receipt of {f['tx'].text[:10]}…")
        c.holds(ans["status"] == 1, f["tx"].label, "the saved receipt's status is not success")
    dep = c.find_all(DEPLOYMENTS, "Sepolia vault v4", r"block\s+(\d+)\s+\(tx\s+`(0x[0-9a-f]{64})`,\s+([\d,]+) gas",
                     "DEPLOYMENTS v4", "block tx gas", "tx")
    for name in ("v4-update-1", "v4-update-2", "v4-release-1"):
        f = hand.get(name)
        d = f and dep.get(f["tx"].text)
        if f and d:
            c.same_doc(d["gas"], f["gas"])
            c.same_doc(d["block"], f["block"])
        elif f:
            c.problem(f"DEPLOYMENTS v4: no row for {name}'s tx")
    u1, u2, rel1 = hand.get("v4-update-1"), hand.get("v4-update-2"), hand.get("v4-release-1")
    f = c.find(DESIGN, "4. Outbound", r"\*\*\(1\) Sepolia \+ the public demo chain, vault v4",
               r"accepted in Sepolia block (\d+) \(([\d,]+) gas\); update 2 .* accepted in block (\d+) \(([\d,]+) gas\)",
               "DESIGN §4 v4 updates", "block1 gas1 block2 gas2")
    if f and u1 and u2:
        c.same_doc(f["block1"], u1["block"])
        c.same_doc(f["gas1"], u1["gas"])
        c.same_doc(f["block2"], u2["block"])
        c.same_doc(f["gas2"], u2["gas"])
    f = c.find(DESIGN, "4. Outbound", r"^3\. \*\*Release, G3", r"in Sepolia block (\d+) \(([\d,]+) gas;",
               "DESIGN §4 v4 release", "block gas")
    if f and rel1:
        c.same_doc(f["block"], rel1["block"])
        c.same_doc(f["gas"], rel1["gas"])
    f = c.find(DESIGN, "12.1 ", r"^\| P3 \|",
               r"updates ([\d,]+) \(1 exit\) and ([\d,]+) \(2 exits\), release ([\d,]+) \(§4\)", "DESIGN §12.1 P3",
               "update1 update2 release")
    if f and u1 and u2 and rel1:
        c.same_doc(f["update1"], u1["gas"])
        c.same_doc(f["update2"], u2["gas"])
        c.same_doc(f["release"], rel1["gas"])
    f = c.find(COMMITTED, "7. Cost estimate", None, r"`release` paid ([\d,]+) gas \(v4, real seal\) and `update` "
               r"([\d,]+) to ([\d,]+) gas", "COMMITTED-AMOUNTS §7 gas", "release low high")
    if f and u1 and u2 and rel1:
        c.same_doc(f["release"], rel1["gas"])
        c.same_doc(f["low"], u2["gas"])
        c.same_doc(f["high"], u1["gas"])
    later = [h["gas"] for k, h in hand.items() if k == "v4-update-2" or k.startswith("catch-up")]
    for rel in PROPOSAL_COPIES:
        f = c.find(rel, None, r"^- \*\*State update\*\*",
                   r"about ([\d,]+) gas for the first, ([\d,]+) to ([\d,]+) since", f"{rel} update gas",
                   "first low high")
        if f and u1 and later:
            c.same(f["first"], u1["gas"].value(), "v4-update-1 README", rounded=True)
            c.same(f["low"], min(g.value() for g in later), "the lowest later update (v4-update-2, catch-up READMEs)",
                   rounded=True)
            c.same(f["high"], max(g.value() for g in later), "the highest later update (same)", rounded=True)


def p3_replay(c):
    """Gas under mainnet rules and Glamsterdam: documented figures equal the replay and GasMeasure records."""
    rpc, osaka, ams = rpc_txs(), replay("osaka"), replay("amsterdam")
    successful = [n for n, t in rpc.items() if t["status"] == 1]
    exact = [n for n, e in ams.items() if e["localGas"] == e["sepoliaGas"] == rpc[n]["gasUsed"]]
    if sorted(exact) != sorted(ams) or sorted(ams) != sorted(successful):
        c.problem("research/gas-replay: the Amsterdam replay does not reproduce every successful Sepolia receipt")
    f = c.find(DESIGN, "6.2 ", r"^- \*\*All \d+ v1 Sepolia receipts", r"\*\*All (\d+) v1 Sepolia receipts were reproduced",
               "DESIGN §6.2 reproduced receipts", "count")
    c.same(f and f["count"], len(exact), "out-amsterdam.json (localGas = sepoliaGas = txs.json gasUsed)")
    f = c.find(GAS_NOTE, "1. ", r"^\*\*Reproduced exactly\.\*\*", r"I fetched the (\d+) successful", "research §1 fetched",
               "count")
    c.same(f and f["count"], len(successful), "txs.json (status 1)")
    f = c.find(GAS_NOTE, "1. ", r"^- With `--hardfork amsterdam`", r"all (\d+) receipts match", "research §1 match", "count")
    c.same(f and f["count"], len(exact), "out-amsterdam.json")
    f = c.find(GAS_NOTE, "1. ", r"^- With `--hardfork osaka`", r"costs: ([\d,]+), ([\d,]+), ([\d,]+) and so on",
               "research §1 Osaka", "vault demo deposit2")
    if f:
        for k, name in (("vault", "createBridgeVault"), ("demo", "createDemoUSDC"), ("deposit2", "deposit2_dUSDC")):
            c.same(f[k], osaka[name]["localGas"], f"out-osaka.json {name}")

    on = {"osaka": deposits("osaka", True), "amsterdam": deposits("amsterdam", True)}
    off = {"osaka": deposits("osaka", False), "amsterdam": deposits("amsterdam", False)}
    # research §3a: the deposit rows name the deposits they come from.
    f = c.find(GAS_NOTE, "3a. ", r"^\| Deploy BridgeVault \|", r"\| ([\d,]+) \| ([\d,]+) \| ([\d,]+) \|$",
               "research §3a deploy", "on off amsterdam", re.M)
    if f:
        c.same(f["on"], osaka["createBridgeVault"]["localGas"], "out-osaka.json")
        c.same(f["off"], osaka["createBridgeVault"]["localGas"], "out-osaka.json (caps are set after creation)")
        c.same(f["amsterdam"], ams["createBridgeVault"]["localGas"], "out-amsterdam.json")
    first = c.find(GAS_NOTE, "3a. ", r"^\| ERC-20 deposit, first ever",
                   r"\(#(\d+)\) \| ([\d,]+) \| ([\d,]+) \| ([\d,]+) / ([\d,]+) \|", "research §3a first deposit",
                   "index on off ams_on ams_off")
    if first:
        i = int(first["index"].text)
        c.same(first["on"], on["osaka"][i], "deps-osaka-true.json")
        c.same(first["off"], off["osaka"][i], "deps-osaka-false.json")
        c.same(first["ams_on"], on["amsterdam"][i], "deps-amsterdam-true.json")
        c.same(first["ams_off"], off["amsterdam"][i], "deps-amsterdam-false.json")
    text = c.doc(GAS_NOTE)
    steady_idx = level_idx = None
    try:
        lo, hi = section_span(text, "3a. ")
        s_lo, s_hi = row_span(text, lo, hi, r"^\| ERC-20 deposit, steady \(")
        steady_idx = [int(x) for x in re.findall(r"#(\d+)", text[s_lo:s_hi])]
        l_lo, l_hi = row_span(text, lo, hi, r"^\| ERC-20 deposit that first reaches a new tree level")
        level_idx = [int(x) for x in re.findall(r"#(\d+)", text[l_lo:l_hi])]
    except LookupError as e:
        c.problem(f"research §3a deposit rows: {e}")
    steady = c.find(GAS_NOTE, "3a. ", r"^\| ERC-20 deposit, steady \(",
                    r"\) \| ([\d,]+) \| ([\d,]+) \| ([\d,]+) / ([\d,]+) \|", "research §3a steady deposit",
                    "on off ams_on ams_off")
    if steady and steady_idx:
        for k, series, name in (("on", on["osaka"], "osaka-true"), ("off", off["osaka"], "osaka-false"),
                                ("ams_on", on["amsterdam"], "amsterdam-true"), ("ams_off", off["amsterdam"], "amsterdam-false")):
            for i in steady_idx:
                c.same(steady[k], series[i], f"deps-{name}.json deposit #{i}")
    levels = c.find(GAS_NOTE, "3a. ", r"^\| ERC-20 deposit that first reaches a new tree level",
                    r"\| ([\d,]+)–([\d,]+) \| ([\d,]+)–([\d,]+) \| ([\d,]+)–([\d,]+) / ([\d,]+)–([\d,]+) \|",
                    "research §3a level deposits", "on_lo on_hi off_lo off_hi ams_on_lo ams_on_hi ams_off_lo ams_off_hi")
    if levels and level_idx:
        for k, series, name in (("on", on["osaka"], "osaka-true"), ("off", off["osaka"], "osaka-false"),
                                ("ams_on", on["amsterdam"], "amsterdam-true"), ("ams_off", off["amsterdam"], "amsterdam-false")):
            vals = [series[i] for i in level_idx]
            c.same(levels[k + "_lo"], min(vals), f"deps-{name}.json, the lowest of {level_idx}")
            c.same(levels[k + "_hi"], max(vals), f"deps-{name}.json, the highest of {level_idx}")
        depth = tree_depth()
        for i in level_idx:
            c.holds((i + 1) & i == 0 and i + 1 <= 2 ** depth, "research §3a level deposits",
                    f"deposit #{i} does not first reach a tree level (its size {i + 1} is not a power of two)")
    if steady_idx:
        for i in steady_idx:
            c.holds((i + 1) & i != 0, "research §3a steady deposits", f"deposit #{i} first reaches a tree level")
    f = c.find(GAS_NOTE, "4. Design", r"the cost of caps on rises from about",
               r"the cost of caps on rises from about (\d+)k to about (\d+)k per deposit", "research §4 caps cost",
               "osaka amsterdam")
    if f:
        for i in [0] + (steady_idx or []):
            c.same(f["osaka"], Decimal(on["osaka"][i] - off["osaka"][i]) / 1000, f"deps-osaka on − off, #{i}",
                   rounded=True)
            c.same(f["amsterdam"], Decimal(on["amsterdam"][i] - off["amsterdam"][i]) / 1000,
                   f"deps-amsterdam on − off, #{i}", rounded=True)
    f = c.find(GAS_NOTE, "3b. ", r"^- A \*\*steady\*\* deposit", r"has (\d+) new slots: about (\d+)k with caps on",
               "research §3b steady", "slots kgas")
    if f and steady_idx:
        c.same(f["slots"], len(vault_growth()["deposit"]), f"{VAULT} (_recordDeposit's new keys)")
        c.same(f["kgas"], Decimal(on["amsterdam"][steady_idx[0]]) / 1000, "deps-amsterdam-true.json", rounded=True)

    # DESIGN §6.2's table: the replay and GasMeasure where they exist, research §3a for the rest (no raw record).
    rows = {
        "deploy": (r"^\| Deploy BridgeVault \|", r"\| ([\d,]+) \| ([\d,]+) \("),
        "first": (r"^\| ERC-20 deposit, first ever \|", r"\| ([\d,]+) \| ([\d,]+) \|$"),
        "steady": (r"^\| ERC-20 deposit, steady \|", r"\| ([\d,]+) \| ([\d,]+) \|$"),
    }
    d = {k: c.find(DESIGN, "6.2 ", row, pat, f"DESIGN §6.2 {k}", "osaka amsterdam", re.M) for k, (row, pat) in rows.items()}
    if d["deploy"]:
        c.same(d["deploy"]["osaka"], osaka["createBridgeVault"]["localGas"], "out-osaka.json createBridgeVault")
        c.same(d["deploy"]["amsterdam"], ams["createBridgeVault"]["localGas"], "out-amsterdam.json createBridgeVault")
    if d["first"] and first:
        i = int(first["index"].text)
        c.same(d["first"]["osaka"], on["osaka"][i], "deps-osaka-true.json")
        c.same(d["first"]["amsterdam"], on["amsterdam"][i], "deps-amsterdam-true.json")
    if d["steady"] and steady_idx:
        c.same(d["steady"]["osaka"], on["osaka"][steady_idx[0]], "deps-osaka-true.json")
        c.same(d["steady"]["amsterdam"], on["amsterdam"][steady_idx[0]], "deps-amsterdam-true.json")
    for label, design_row, note_row, note_pat in (
        ("ETH deposits", r"^\| ETH deposit, first / second \|", r"^\| ETH deposit, first / second \|",
         r"\| ([\d,]+) / ([\d,]+) \| [\d,]+ / [\d,]+ \| ([\d,]+) / ([\d,]+) \(caps on\) \|"),
        ("release", r"^\| `release`, first / same recipient again \|", r"^\| `release`, first / same recipient again \|",
         r"\| ([\d,]+) / ([\d,]+) \| [\d,]+ / [\d,]+ \| ([\d,]+) / ([\d,]+) \(caps on\) \|"),
    ):
        a = c.find(DESIGN, "6.2 ", design_row, r"\| ([\d,]+) / ([\d,]+) \| ([\d,]+) / ([\d,]+) \|",
                   f"DESIGN §6.2 {label}", "osaka1 osaka2 ams1 ams2")
        b = c.find(GAS_NOTE, "3a. ", note_row, note_pat, f"research §3a {label}", "osaka1 osaka2 ams1 ams2")
        if a and b:
            for k in ("osaka1", "osaka2", "ams1", "ams2"):
                c.same_doc(a[k], b[k])
    a = c.find(DESIGN, "6.2 ", r"^\| `update`, 1 exit / 32 exits \|", r"\| ([\d,]+) / ([\d,]+) \| ([\d,]+) / ([\d,]+) \|",
               "DESIGN §6.2 update", "osaka1 osaka32 ams1 ams32")
    b1 = c.find(GAS_NOTE, "3a. ", r"^\| `update`, 1 exit \(first update\) \|", r"\| ([\d,]+) \| same \| ([\d,]+) \|",
                "research §3a update 1 exit", "osaka ams")
    b32 = c.find(GAS_NOTE, "3a. ", r"^\| `update`, 32 exits \|", r"\| ([\d,]+) \| same \| ([\d,]+) \|",
                 "research §3a update 32 exits", "osaka ams")
    if a and b1 and b32:
        c.same_doc(a["osaka1"], b1["osaka"])
        c.same_doc(a["ams1"], b1["ams"])
        c.same_doc(a["osaka32"], b32["osaka"])
        c.same_doc(a["ams32"], b32["ams"])


def p3_groth16(c):
    """The Groth16 verification estimate is the arithmetic of its measured figures, and DESIGN copies them."""
    m = c.find(GAS_NOTE, "3a. ", r"^- estimateGas for a direct `verify` call",
               r"\*\*Sepolia ([\d,]+); local Amsterdam ([\d,]+); local Osaka ([\d,]+)\*\*", "research Groth16 estimates",
               "sepolia amsterdam osaka")
    i = c.find(GAS_NOTE, "3a. ", r"^- Osaka intrinsic for that",
               r"is ([\d,]+), so verification execution is about \*\*([\d.]+)k\*\* \(derived\)\. Inside `update`/`release` "
               r"it adds about (\d+)k", "research Groth16 derived", "intrinsic kgas added")
    note = c.find(GAS_NOTE, "3a. ", r"^- Add Groth16 verification", r"about \*\*\+(\d+)k\*\*", "research §3a note", "kgas")
    if m and i:
        exec_gas = m["osaka"].value() - i["intrinsic"].value()
        c.same(i["kgas"], exec_gas / 1000, "local Osaka estimate − intrinsic (its own figures)")
        c.same(i["added"], exec_gas / 1000, "the same, rounded", rounded=True)
        c.same(note and note["kgas"], exec_gas / 1000, "the same, rounded", rounded=True)
    d = c.find(DESIGN, "6.2 ", r"^  - It was measured by `estimateGas`",
               r"([\d,]+) on Sepolia, ([\d,]+) under local Osaka, minus ([\d,]+) intrinsic, so about ([\d.]+)k",
               "DESIGN §6.2 Groth16", "sepolia osaka intrinsic kgas")
    if d and m and i:
        c.same_doc(d["sepolia"], m["sepolia"])
        c.same_doc(d["osaka"], m["osaka"])
        c.same_doc(d["intrinsic"], i["intrinsic"])
        c.same(d["kgas"], (d["osaka"].value() - d["intrinsic"].value()) / 1000, "its own figures")
    f = c.find(DESIGN, "6.2 ", r"^- \*\*Mock verifier in all rows\.\*\*", r"\*\*about (\d+)k execution gas\*\*",
               "DESIGN §6.2 Groth16 total", "kgas")
    if f and m and i:
        c.same(f["kgas"], (m["osaka"].value() - i["intrinsic"].value()) / 1000, "research Groth16 figures", rounded=True)


# --------------------------------------------------------------------------------------------- P5

def p5_stages(c):
    """Each stage figure the documents give (finality wait, update cadence, proving, verification, delays)
    equals its record; DESIGN's derived figures are their arithmetic."""
    spe, = record(CODEC, r"pub const SLOTS_PER_EPOCH: u64 = (\d+);")
    sps = load(LC_INPUTS)["chain"]["seconds_per_slot"]["v"]
    f = c.find(DESIGN, "6.1a ", r"^\| \*\*Inbound finality\*\*",
               r"\((\d+) × (\d+) × (\d+) s = ([\d.]+) min, computed from the spec constants\)", "DESIGN §6.1a finality",
               "epochs slots seconds minutes")
    if f:
        c.same(f["slots"], int(spe), f"{CODEC} SLOTS_PER_EPOCH")
        c.same(f["seconds"], sps, f"{LC_INPUTS} chain.seconds_per_slot")
        c.used(f["epochs"])
        c.same(f["minutes"], f["epochs"].value() * int(spe) * sps / Decimal(60),
               f"{f['epochs'].label} × SLOTS_PER_EPOCH × seconds per slot")
    pol = c.find(POL_NOTE, None, r"^- Testnet: ", r"Testnet: (\d+) s slots, f = 1/(\d+)", "PoL note testnet slots",
                 "slot f")
    k = c.find(L1_NOTE, None, r"^  - Spec value: k = ", r"k = ([\d,]+), about (\d+) h at f = 1/(\d+)", "L1 note spec k",
               "k hours f")
    kt = c.find(L1_NOTE, None, r"^  - Testnet template: k = ", r"k = (\d+), about (\d+) h", "L1 note testnet k", "k hours")
    if pol and k and kt:
        per_block = pol["slot"].value() * pol["f"].value()
        c.same(k["hours"], k["k"].value() * per_block / 3600, "k × slots per block × slot length", rounded=True)
        c.same(kt["hours"], kt["k"].value() * per_block / 3600, "the same", rounded=True)
        c.same_doc(k["f"], pol["f"])
    f = c.find(DESIGN, "6.1a ", r"^\| \*\*Outbound finality",
               r"k = ([\d,]+) blocks in the spec \(about (\d+) h at f = 1/(\d+)\), k = (\d+) in the testnet template "
               r"\(about (\d+) h\)", "DESIGN §6.1a G2 depth", "k hours f kt hours_t")
    if f and k and kt:
        c.same_doc(f["k"], k["k"])
        c.same_doc(f["hours"], k["hours"])
        c.same_doc(f["f"], k["f"])
        c.same_doc(f["kt"], kt["k"])
        c.same_doc(f["hours_t"], kt["hours"])

    # Update availability on our chain: the follower's loop.
    interval, = record(LC_HANDOFF, r"^INTERVAL=\$\{INTERVAL:-(\d+)\}$", re.M)
    f = c.find(USERS, "Claim (LEZ)", None, r"then up to (\d+) minutes on our chain", "USERS claim wait", "minutes")
    c.same(f and f["minutes"], Decimal(interval) / 60, f"{LC_HANDOFF} INTERVAL default")

    # Proof generation on the user's machine (deposit side) and the inbound on-chain step.
    s, wall, fp = proved(f"{RUN2}/out-claim-private.log")
    f = c.find(DESIGN, "9.0a ", r"^\| \*\*Private attested claim\*\*",
               r"\*\*([\d.]+) s\*\*, peak footprint \*\*([\d,]+) MB\*\* \(guard wall ([\d,]+) s\)",
               "DESIGN §9.0a private claim", "seconds peak wall")
    if f:
        c.same(f["seconds"], s, f"{RUN2}/out-claim-private.log")
        c.same(f["peak"], fp, f"{RUN2}/out-claim-private.log")
        c.same(f["wall"], wall, f"{RUN2}/out-claim-private.log")
    f = c.find(USERS, "Claim (LEZ)", None, r"about (\d+) minutes and [\d.]+ GB of\s+memory", "USERS claim proof", "minutes")
    c.same(f and f["minutes"], s / 60, f"{RUN2}/out-claim-private.log", rounded=True)
    f = c.find(COMMITTED, "7. Cost estimate", None, r"Today's private claim proof took ([\d.]+) s at ([\d,]+) MB peak",
               "COMMITTED-AMOUNTS §7 claim proof", "seconds peak")
    if f:
        c.same(f["seconds"], s, f"{RUN2}/out-claim-private.log")
        c.same(f["peak"], fp, f"{RUN2}/out-claim-private.log")
    s1, wall1, fp1 = proved(f"{RUN1}/out-claim.log")
    f = c.find(DESIGN, "3.3a ", r"^- \*\*Proof:\*\*",
               r"proved and submitted in \*\*([\d.]+) s\*\* \(guard wall ([\d,]+) s\), peak footprint \*\*([\d,]+) MB\*\*",
               "DESIGN §3.3a proof", "seconds wall peak")
    if f:
        c.same(f["seconds"], s1, f"{RUN1}/out-claim.log")
        c.same(f["wall"], wall1, f"{RUN1}/out-claim.log")
        c.same(f["peak"], fp1, f"{RUN1}/out-claim.log")
    s2, wall2, fp2 = proved(V2_PRIVATE_CLAIM)
    v1 = c.find(CLAIM_NOTE, "v1 (superseded", r"`attested/out-private-claim\.log`",
                r'"proved and submitted in ([\d.]+)s", "applied in block \d+", "guard: exit=0 wall=(\d+)s '
                r'peak_footprint=(\d+)MB"', "research v1 private claim log (P5)", "seconds wall peak")
    for row, label, rec in (
        (r"^\| v1 \(pre-fix\) \| \*\*private V\*\*", "DESIGN §3.3 v1 private claim", None),
        (r"^\| v2 \(fixed\) \| \*\*private V2\*\*", "DESIGN §3.3 v2 private claim", (s2, wall2, fp2)),
    ):
        f = c.find(DESIGN, "3.3 ", row, r"in \*\*([\d.]+) s\*\*, peak footprint \*\*([\d,]+) MB\*\* \(wall ([\d,]+) s\)",
                   label, "seconds peak wall")
        if not f:
            continue
        if rec:
            c.same(f["seconds"], rec[0], V2_PRIVATE_CLAIM)
            c.same(f["wall"], rec[1], V2_PRIVATE_CLAIM)
            c.same(f["peak"], rec[2], V2_PRIVATE_CLAIM)
        elif v1:
            c.same_doc(f["seconds"], v1["seconds"])
            c.same_doc(f["wall"], v1["wall"])
            c.same_doc(f["peak"], v1["peak"])
    ms_, = record(f"{RUN2}/out-claim-public.log", r"submitted in ([\d.]+)ms")
    f = c.find(DESIGN, "9.0a ", r"^\| \*\*Public attested claim\*\*", r"submitted in ([\d.]+) ms", "DESIGN §9.0a public send",
               "ms")
    c.same(f and f["ms"], Decimal(ms_), f"{RUN2}/out-claim-public.log")

    # Redemption side: the vaults' release delays and the v7 contest window.
    v1d = c.find(DEPLOYMENTS, "Sepolia DEMO vault v1", r"^\| `minReleaseDelay_` \|", r"\| ([\d,]+) \((\d+) day\) \|",
                 "DEPLOYMENTS v1 release delay", "seconds days")
    if v1d:
        c.same(v1d["days"], v1d["seconds"].value() / 86400, "its seconds")
    v2d = c.find(DEPLOYMENTS, "Sepolia DEMO vault v2", r"^\| Configuration \| the same as v1", r"(\d+)-day release delay",
                 "DEPLOYMENTS v2 release delay", "days")
    v3d = c.find(DEPLOYMENTS, "Sepolia DEMO vault v3", r"^\| `minReleaseDelay\(\)` \|", r"\| ([\d,]+) s \((\d+) minutes;",
                 "DEPLOYMENTS v3 release delay", "seconds minutes")
    if v3d:
        c.same(v3d["minutes"], v3d["seconds"].value() / 60, "its seconds")
    f = c.find(DESIGN, "6.1a ", r"^\| \*\*Release delay\*\*", r"v1/v2 Sepolia: (\d+) day; v3 demo plan: (\d+) min",
               "DESIGN §6.1a release delays", "days minutes")
    if f and v1d and v2d and v3d:
        c.same_doc(f["days"], v1d["days"])
        c.same_doc(f["days"], v2d["days"])
        c.same(f["minutes"], v3d["seconds"].value() / 60, "DEPLOYMENTS v3 minReleaseDelay()")
    v7 = c.find(DEPLOYMENTS, "Sepolia vaults v6 and v7", r"^- \*\*v7\*\*", r"with a (\d+) s contest window",
                "DEPLOYMENTS v7 window", "seconds")
    f = c.find(DESIGN, "4. Outbound", r"^   - \*\*Sequencer-signature route", r"after a (\d+) s test window",
               "DESIGN §4 v7 window", "seconds")
    c.same_doc(f and f["seconds"], v7 and v7["seconds"])


def p5_privacy_delay(c):
    """The privacy-motivated delay the documents give equals the code that draws it."""
    lo_h = Decimal(rust_const(DELAY, "CLAIM_DELAY_MIN_S")) / 3600
    hi_h = Decimal(rust_const(DELAY, "CLAIM_DELAY_MAX_S")) / 3600
    rel_h = Decimal(rust_const(DELAY, "RELEASE_DELAY_MAX_S")) / 3600
    small, = record(PLAN, r"pub const SMALL_SET: u64 = (\d+);")
    f = c.find(USERS, "2. What is public", None,
               r"Each deposit gets one random time, (\d+)–(\d+) h after it can be\s+claimed, and each exit one random "
               r"time within (\d+) h after", "USERS privacy delay", "low high release")
    if f:
        c.same(f["low"], lo_h, f"{DELAY} CLAIM_DELAY_MIN_S")
        c.same(f["high"], hi_h, f"{DELAY} CLAIM_DELAY_MAX_S")
        c.same(f["release"], rel_h, f"{DELAY} RELEASE_DELAY_MAX_S")
    f = c.find(USERS, "2. What is public", None, r"the mini-app warns below (\d+) deposits of the same amount",
               "USERS small set", "count")
    c.same(f and f["count"], int(small), f"{PLAN} SMALL_SET")

    row = r"^\| \*\*Claim timing \(privacy delay, client side\)\*\* \|"
    cells = c.find(DESIGN, "6.1a ", row, r"^\| [^|]+ \| ([^|]+) \| ([^|]+) \|", "DESIGN §6.1a claim timing",
                   "today proposal")
    if not cells:
        return
    today = cells["today"]
    consts = {}
    for p in sorted((ROOT / BRIDGE_APP_SRC).glob("*.rs")):
        for name in re.findall(r"pub const ([A-Z][A-Z0-9_]+)\b", p.read_text(encoding="utf-8")):
            consts.setdefault(name, p.name)
    # Every constant the cell names exists in the bridge app's code.
    for i, m in enumerate(re.finditer(r"`([A-Z][A-Z0-9_]{2,})`", today.text), 1):
        fig = Fig(f"DESIGN §6.1a claim timing: constant {i}", DESIGN, today.start + m.start(1),
                  today.start + m.end(1), m.group(1))
        c.text_is(fig, m.group(1) if m.group(1) in consts else f"(no such constant in {BRIDGE_APP_SRC})",
                  f"{BRIDGE_APP_SRC}/*.rs", m.group(1) + "_X")
    # Every source file it names is one of the bridge app's.
    for i, m in enumerate(re.finditer(r"`(\w+\.rs)`", today.text), 1):
        fig = Fig(f"DESIGN §6.1a claim timing: source file {i}", DESIGN, today.start + m.start(1),
                  today.start + m.end(1), m.group(1))
        c.text_is(fig, m.group(1) if (ROOT / BRIDGE_APP_SRC / m.group(1)).is_file() else f"(no such file in {BRIDGE_APP_SRC})",
                  BRIDGE_APP_SRC, "x" + m.group(1))
    # Its hours and its small-set threshold are the code's.
    f = c.find(DESIGN, "6.1a ", row, r"uniform between (\d+) h and (\d+) h after it can be claimed", "DESIGN §6.1a claim draw",
               "low high")
    if f:
        c.same(f["low"], lo_h, f"{DELAY} CLAIM_DELAY_MIN_S")
        c.same(f["high"], hi_h, f"{DELAY} CLAIM_DELAY_MAX_S")
    f = c.find(DESIGN, "6.1a ", row, r"one release time per exit within (\d+) h after", "DESIGN §6.1a release draw", "hours")
    c.same(f and f["hours"], rel_h, f"{DELAY} RELEASE_DELAY_MAX_S")
    f = c.find(DESIGN, "6.1a ", row, r"warns below (\d+) deposits of the same amount", "DESIGN §6.1a small set", "count")
    c.same(f and f["count"], int(small), f"{PLAN} SMALL_SET")
    f = c.find(DESIGN, "6.1a ", row, r"uniform between (\d+) h and (\d+) h after the deposit becomes claimable",
               "DESIGN §6.1a proposed draw", "low high")
    if f:
        c.same(f["low"], lo_h, f"{DELAY} CLAIM_DELAY_MIN_S")
        c.same(f["high"], hi_h, f"{DELAY} CLAIM_DELAY_MAX_S")
    f = c.find(DESIGN, "6.1a ", row, r"releases likewise within (\d+) h after", "DESIGN §6.1a proposed release", "hours")
    c.same(f and f["hours"], rel_h, f"{DELAY} RELEASE_DELAY_MAX_S")


UNIT_SECONDS = {"ms": Decimal("0.001"), "s": Decimal(1), "min": Decimal(60), "h": Decimal(3600), None: Decimal(1)}


def sum_cell(c, cell, label, expected):
    """One total of a latency table, `a + b + … = [H h ]M min`: term i states what `expected[i]` gives (a
    figure of the same unit, or a (value, source) pair), in that unit, and the result is the terms' sum."""
    if cell is None:
        return
    text = cell.text
    eq = text.find(" = ")
    if eq < 0:
        c.problem(f"{label}: {cell.rel}: no ' = ' in {text!r}")
        return
    terms = list(re.finditer(r"(?<![\w.])(\d(?:[\d,]*\d)?(?:\.\d+)?)(?: (ms|s|min|h)\b)?", text[:eq]))
    if len(terms) != len(expected):
        c.problem(f"{label}: {cell.rel}: {len(terms)} terms in {text[:eq]!r}, its stages give {len(expected)}")
        return
    total = Decimal(0)
    for i, (m, (want, unit)) in enumerate(zip(terms, expected), 1):
        fig = Fig(f"{label}: term {i}", cell.rel, cell.start + m.start(1), cell.start + m.end(1), m.group(1))
        c.holds(m.group(2) == unit, fig.label, f"in {m.group(2)!r}; its stage is in {unit!r}")
        if isinstance(want, Fig):
            c.same_doc(fig, want)
        else:
            c.same(fig, want[0], want[1])
        total += fig.value() * UNIT_SECONDS[m.group(2)]
    r = re.match(r" = (?:(\d+) h )?([\d.]+) min\b", text[eq:])
    if not r:
        c.problem(f"{label}: {cell.rel}: no '= [H h ]M min' result in {text[eq:]!r}")
        return
    hours = int(total // 3600)
    if r.group(1) is None:
        c.holds(hours == 0, f"{label}: result", f"no hours given, the sum is {total} s")
        hours = 0
    else:
        c.same(Fig(f"{label}: hours", cell.rel, cell.start + eq + r.start(1), cell.start + eq + r.end(1), r.group(1)),
               hours, "the sum of its terms")
    c.same(Fig(f"{label}: minutes", cell.rel, cell.start + eq + r.start(2), cell.start + eq + r.end(2), r.group(2)),
           (total - hours * 3600) / 60, "the sum of its terms")


def totals_row(c, heading, route_row, label):
    """The shortest and longest cells of a route's row in a totals table (not figures themselves)."""
    return c.find(DESIGN, heading, route_row, r"^\| [^|]+ \| ([^|]+) \| ([^|]+) \|$", label, "shortest longest")


def p5_latency(c):
    """DESIGN §6.1b: each stage time of the deposit and redemption tables equals its record or the code's
    setting, and each route's total is the sum of its stages' times."""
    spe, = record(CODEC, r"pub const SLOTS_PER_EPOCH: u64 = (\d+);")
    sps = load(LC_INPUTS)["chain"]["seconds_per_slot"]["v"]
    poll, = record(ATTESTER, r'^POLL = max\(\d+, int\(os\.environ\.get\("POLL", "(\d+)"\)\)\)$', re.M)
    interval, = record(LC_HANDOFF, r"^INTERVAL=\$\{INTERVAL:-(\d+)\}$", re.M)
    claim_lo = Decimal(rust_const(DELAY, "CLAIM_DELAY_MIN_S"))
    claim_hi = Decimal(rust_const(DELAY, "CLAIM_DELAY_MAX_S"))
    rel_lo = Decimal(rust_const(DELAY, "RELEASE_DELAY_MIN_S"))
    rel_hi = Decimal(rust_const(DELAY, "RELEASE_DELAY_MAX_S"))
    early = "Claim and Release refuse to send unless the person explicitly chooses `claim_early`"
    early_src = f"{DELAY} ({early!r}: nothing to wait for once chosen)"
    run1_s, _, _ = proved(f"{RUN1}/out-claim.log")
    run2_s, _, _ = proved(f"{RUN2}/out-claim-private.log")
    pub_ms, = record(f"{RUN2}/out-claim-public.log", r"submitted in ([\d.]+)ms")
    gate = strip_comments(read(L1SIG_GATE))
    bound_h, = record(L1SIG_GATE, r"uint64 public constant MIN_L1_FINALITY_BOUND = (\d+) hours;")
    margin_h, = record(L1SIG_GATE, r"uint64 public constant WATCHER_MARGIN = (\d+) hours;")

    # Deposit.
    dep = "Deposit latency"
    fin = c.find(DESIGN, dep, r"^\| Ethereum finality \|", r"about ([\d.]+) min \((\d+) × (\d+) × (\d+) s\)",
                 "DESIGN §6.1b finality", "minutes epochs slots seconds")
    if fin:
        c.same(fin["slots"], int(spe), f"{CODEC} SLOTS_PER_EPOCH")
        c.same(fin["seconds"], sps, f"{LC_INPUTS} chain.seconds_per_slot")
        c.used(fin["epochs"])
        c.same(fin["minutes"], fin["epochs"].value() * int(spe) * sps / Decimal(60),
               f"{fin['epochs'].label} × SLOTS_PER_EPOCH × seconds per slot")
    att = c.find(DESIGN, dep, r"^\| Claimable on LEZ, v5 \|", r"at most (\d+) s until its next read", "DESIGN §6.1b attester",
                 "seconds")
    c.same(att and att["seconds"], int(poll), f"{ATTESTER} POLL default")
    fol = c.find(DESIGN, dep, r"^\| Claimable on LEZ, v6 and v7 \|", r"up to (\d+) min \(it runs every ([\d,]+) s\)",
                 "DESIGN §6.1b follower", "minutes seconds")
    if fol:
        c.same(fol["minutes"], Decimal(interval) / 60, f"{LC_HANDOFF} INTERVAL default")
        c.same(fol["seconds"], int(interval), f"{LC_HANDOFF} INTERVAL default")
    cpd = c.find(DESIGN, dep, r"^\| Privacy delay \|", r"(\d+) h to (\d+) h after the deposit can be claimed; (\d+) with `claim_early`",
                 "DESIGN §6.1b claim delay", "low high early")
    if cpd:
        c.same(cpd["low"], claim_lo / 3600, f"{DELAY} CLAIM_DELAY_MIN_S")
        c.same(cpd["high"], claim_hi / 3600, f"{DELAY} CLAIM_DELAY_MAX_S")
        c.same(cpd["early"], 0, early_src)
    c.holds(early in read(DELAY), "DESIGN §6.1b claim delay: early", f"{DELAY} no longer says {early!r}")
    prv = c.find(DESIGN, dep, r"^\| Private claim \|",
                 r"([\d.]+) s \(an operator-attested root, .*?\); ([\d.]+) s \(a light-client root", "DESIGN §6.1b private claim",
                 "attested light")
    if prv:
        c.same(prv["attested"], run1_s, f"{RUN1}/out-claim.log")
        c.same(prv["light"], run2_s, f"{RUN2}/out-claim-private.log")
    blk = c.find(LC_COSTS, "P5: latency", r"^LEZ block time over the run: ", r"run: ([\d.]+) s per block",
                 "docs/LC-COSTS.md P5 LEZ block time", "seconds")
    f = c.find(DESIGN, dep, r"^\| Claim in a LEZ block \|", r"blocks came every ([\d.]+) s over the RFP-021 run",
               "DESIGN §6.1b LEZ block", "seconds")
    c.same_doc(f and f["seconds"], blk and blk["seconds"])
    pub = c.find(DESIGN, dep, r"^\| Public claim \|", r"([\d.]+) ms \(a light-client root", "DESIGN §6.1b public claim", "ms")
    c.same(pub and pub["ms"], Decimal(pub_ms), f"{RUN2}/out-claim-public.log")
    t5 = totals_row(c, dep, r"^\| v5 \|", "DESIGN §6.1b deposit v5")
    t67 = totals_row(c, dep, r"^\| v6, v7 \|", "DESIGN §6.1b deposit v6, v7")
    if fin and att and cpd and prv and t5:
        sum_cell(c, t5["shortest"], "DESIGN §6.1b deposit v5 shortest",
                 [(fin["minutes"], "min"), ((0, f"{ATTESTER}: a root read at once"), None), ((0, early_src), None)])
        sum_cell(c, t5["longest"], "DESIGN §6.1b deposit v5 longest",
                 [(fin["minutes"], "min"), (att["seconds"], "s"), (cpd["high"], "h"), (prv["attested"], "s")])
    if fin and fol and cpd and prv and pub and t67:
        sum_cell(c, t67["shortest"], "DESIGN §6.1b deposit v6, v7 shortest",
                 [(fin["minutes"], "min"), ((0, f"{LC_HANDOFF}: an update right after finality"), None),
                  ((0, early_src), None), (pub["ms"], "ms")])
        sum_cell(c, t67["longest"], "DESIGN §6.1b deposit v6, v7 longest",
                 [(fin["minutes"], "min"), (fol["minutes"], "min"), (cpd["high"], "h"), (prv["light"], "s")])

    # Redemption.
    red = "Redemption latency"
    v8b = c.find(DESIGN, red, r"^\| LEZ finality, v8 \(not deployed\) \|",
                 r"a dispute adds at least (\d+) h \(the finality bound\) and a fresh contest window", "DESIGN §6.1b v8 bound",
                 "hours")
    c.same(v8b and v8b["hours"], int(bound_h), f"{L1SIG_GATE} MIN_L1_FINALITY_BOUND")
    c.holds("if (t.minCountedTs < t.anchorTs + uint256(L1_FINALITY_BOUND) * 1000" in gate, "DESIGN §6.1b v8 bound: hours",
            f"{L1SIG_GATE} resolve no longer waits L1_FINALITY_BOUND for a deep checkpoint")
    c.holds("if (c.l1FinalityBound < MIN_L1_FINALITY_BOUND) revert WindowTooShort();" in gate, "DESIGN §6.1b v8 bound: hours",
            f"{L1SIG_GATE} no longer refuses a bound under MIN_L1_FINALITY_BOUND")
    k = c.find(L1_NOTE, None, r"^  - Spec value: k = ", r"k = ([\d,]+), about (\d+) h at f = 1/(\d+)", "L1 note spec k (P5 table)",
               "k hours f")
    kt = c.find(L1_NOTE, None, r"^  - Testnet template: k = ", r"k = (\d+), about (\d+) h", "L1 note testnet k (P5 table)",
                "k hours")
    g2 = c.find(DESIGN, red, r"^\| LEZ finality, G2 ",
                r"about (\d+) h \(k = ([\d,]+), the spec\) or about (\d+) h \(k = (\d+), the testnet template\)",
                "DESIGN §6.1b G2 depth", "hours k hours_t kt")
    if g2 and k and kt:
        c.same_doc(g2["hours"], k["hours"])
        c.same_doc(g2["k"], k["k"])
        c.same_doc(g2["hours_t"], kt["hours"])
        c.same_doc(g2["kt"], kt["k"])
    r1 = c.find(readme("v4-update-1"), None, None, r"\((\d+) blocks,.*?([\d.]+) s of proving", "v4-update-1 README (P5)",
                "blocks seconds", re.S)
    r2 = c.find(readme("v4-update-2"), None, None, r"\((\d+) blocks,.*?([\d,.]+) s of proving", "v4-update-2 README (P5)",
                "blocks seconds", re.S)
    v5 = c.find(readme("v5-update-1"), None, None, r"\(([\d,]+) blocks,.*?([\d,.]+) s of proving", "v5-update-1 README (P5)",
                "blocks seconds", re.S)
    cu = c.find(CATCHUP, None, r"^\| LEZ blocks \|", r"\| \d+\.\.\d+ \((\d+) blocks, .*?\| \d+\.\.\d+ \((\d+) blocks,",
                "catch-up blocks (P5)", "blocks1 blocks2")
    ct = c.find(CATCHUP, None, r"^\| proving time \|", r"\| ([\d,.]+) s \(\d+ h \d+ min\) \| ([\d,.]+) s \(\d+ min\) \|",
                "catch-up proving time (P5)", "first second")
    u4 = c.find(DESIGN, red, r"^\| Update proof, v4 \|", r"([\d,.]+) s \((\d+) blocks\) and ([\d,.]+) s \((\d+) blocks\)",
                "DESIGN §6.1b v4 update proof", "s1 b1 s2 b2")
    if u4 and r1 and r2:
        c.same_doc(u4["s1"], r1["seconds"])
        c.same_doc(u4["b1"], r1["blocks"])
        c.same_doc(u4["s2"], r2["seconds"])
        c.same_doc(u4["b2"], r2["blocks"])
    u5 = c.find(DESIGN, red, r"^\| Update proof, v5 and v6 ",
                r"([\d,.]+) s \(([\d,]+) blocks\) to ([\d,.]+) s \(([\d,]+) blocks, v5's first update\)",
                "DESIGN §6.1b v5 update proof", "s1 b1 s2 b2")
    if u5 and v5 and cu and ct:
        c.same_doc(u5["s1"], ct["second"])
        c.same_doc(u5["b1"], cu["blocks2"])
        c.same_doc(u5["s2"], v5["seconds"])
        c.same_doc(u5["b2"], v5["blocks"])
    w1 = c.find(readme("v4-update-1"), None, None, r"public run \d+: Groth16 in ([\d.]+) s", "v4-update-1 README wrap (P5)",
                "seconds")
    wr = c.find(DESIGN, red, r"^\| Update wrap \|", r"\| ([\d.]+) s \(v4's update image\)", "DESIGN §6.1b update wrap", "seconds")
    c.same_doc(wr and wr["seconds"], w1 and w1["seconds"])
    d4 = c.find(DEPLOYMENTS, "Sepolia vault v4", r"^\| `minReleaseDelay\(\)` \|", r"\| ([\d,]+) s \(1 hour",
                "DEPLOYMENTS v4 release delay", "seconds")
    d5 = c.find(DEPLOYMENTS, "Sepolia vault v5", r"^\| `minReleaseDelay\(\)` \|", r"\| (\d+); the ETH token's delay (\d+)",
                "DEPLOYMENTS v5 release delay", "vault token")
    v7 = c.find(DEPLOYMENTS, "Sepolia vaults v6 and v7", r"^- \*\*v7\*\*", r"with a (\d+) s contest window",
                "DEPLOYMENTS v7 window (P5)", "seconds")
    dv4 = c.find(DESIGN, red, r"^\| Vault delay, v4 \|", r"\| (\d+) h \(([\d,]+) s\) \|", "DESIGN §6.1b v4 delay", "hours seconds")
    if dv4 and d4:
        c.same_doc(dv4["seconds"], d4["seconds"])
        c.same(dv4["hours"], d4["seconds"].value() / 3600, f"{d4['seconds'].label} ({DEPLOYMENTS})")
    dv5 = c.find(DESIGN, red, r"^\| Vault delay, v5 \|", r"\| none \| (\d+) \|", "DESIGN §6.1b v5 delay", "seconds")
    if dv5 and d5:
        c.same_doc(dv5["seconds"], d5["vault"])
        c.same_doc(dv5["seconds"], d5["token"])
    cw7 = c.find(DESIGN, red, r"^\| Contest window, v7 \|", r"\| (\d+) s \(a test-only setting\) \|", "DESIGN §6.1b v7 window",
                 "seconds")
    c.same_doc(cw7 and cw7["seconds"], v7 and v7["seconds"])
    cw8 = c.find(DESIGN, red, r"^\| Contest window, v8 \(not deployed\) \|",
                 r"at least the finality bound \+ (\d+) h, so at least (\d+) h \|", "DESIGN §6.1b v8 window", "margin hours")
    if cw8:
        c.same(cw8["margin"], int(margin_h), f"{L1SIG_GATE} WATCHER_MARGIN")
        c.same(cw8["hours"], int(bound_h) + int(margin_h), f"{L1SIG_GATE} MIN_L1_FINALITY_BOUND + WATCHER_MARGIN")
    c.holds("if (uint256(c.contestWindow) < uint256(c.l1FinalityBound) + WATCHER_MARGIN) revert WindowTooShort();" in gate,
            "DESIGN §6.1b v8 window: hours", f"{L1SIG_GATE} no longer refuses a window under the bound + WATCHER_MARGIN")
    rpd = c.find(DESIGN, red, r"^\| Privacy delay \|", r"(\d+) s to (\d+) h after the exit can be released; (\d+) with `claim_early`",
                 "DESIGN §6.1b release delay", "low high early")
    if rpd:
        c.same(rpd["low"], rel_lo, f"{DELAY} RELEASE_DELAY_MIN_S")
        c.same(rpd["high"], rel_hi / 3600, f"{DELAY} RELEASE_DELAY_MAX_S")
        c.same(rpd["early"], 0, early_src)
    rel = c.find(readme("v4-release-1"), None, None, r"([\d.]+) s of proving, peak footprint", "v4-release-1 README (P5)", "seconds")
    relw = c.find(readme("v4-release-1"), None, None, r"public run \d+: Groth16 in ([\d.]+) s", "v4-release-1 README wrap (P5)",
                  "seconds")
    rp = c.find(DESIGN, red, r"^\| Release proof and wrap \|", r"([\d.]+) s to prove, ([\d.]+) s to wrap", "DESIGN §6.1b release",
                "prove wrap")
    if rp and rel and relw:
        c.same_doc(rp["prove"], rel["seconds"])
        c.same_doc(rp["wrap"], relw["seconds"])
    if not (u4 and u5 and wr and dv4 and dv5 and cw7 and cw8 and v8b and rpd and rp):
        return
    zero_early = ((0, early_src), None)
    tail = [(rp["prove"], "s"), (rp["wrap"], "s")]
    t4 = totals_row(c, red, r"^\| v4 \|", "DESIGN §6.1b redemption v4")
    t5 = totals_row(c, red, r"^\| v5 \|", "DESIGN §6.1b redemption v5")
    t7 = totals_row(c, red, r"^\| v7 \|", "DESIGN §6.1b redemption v7")
    t8 = totals_row(c, red, r"^\| v8 \(not deployed\) \|", "DESIGN §6.1b redemption v8")
    if t4:
        sum_cell(c, t4["shortest"], "DESIGN §6.1b redemption v4 shortest",
                 [(u4["s1"], "s"), (wr["seconds"], "s"), (dv4["seconds"], "s"), zero_early] + tail)
        sum_cell(c, t4["longest"], "DESIGN §6.1b redemption v4 longest",
                 [(u4["s2"], "s"), (wr["seconds"], "s"), (dv4["seconds"], "s"), (rpd["high"], "h")] + tail)
    if t5:
        sum_cell(c, t5["shortest"], "DESIGN §6.1b redemption v5 shortest",
                 [(u5["s1"], "s"), (wr["seconds"], "s"), (dv5["seconds"], None), zero_early] + tail)
        sum_cell(c, t5["longest"], "DESIGN §6.1b redemption v5 longest",
                 [(u5["s2"], "s"), (wr["seconds"], "s"), (dv5["seconds"], None), (rpd["high"], "h")] + tail)
    if t7:
        sum_cell(c, t7["shortest"], "DESIGN §6.1b redemption v7 shortest", [(cw7["seconds"], "s"), zero_early] + tail)
        sum_cell(c, t7["longest"], "DESIGN §6.1b redemption v7 longest", [(cw7["seconds"], "s"), (rpd["high"], "h")] + tail)
    if t8:
        f = c.find(DESIGN, red, r"^\| v8 \(not deployed\) \|", r"at least (\d+) h \(its contest window\), before its proofs",
                   "DESIGN §6.1b redemption v8 shortest", "hours")
        c.same_doc(f and f["hours"], cw8["hours"])
        c.holds(not re.search(r"\d", t8["longest"].text), "DESIGN §6.1b redemption v8 longest",
                "gives a figure; its waits are set at deploy")


# --------------------------------------------------------------------------------------------- P6

def p6_resources(c):
    """Time and memory of each off-chain component equal their records; components with no record say so."""
    upd_s, = record(f"{RUN2}/summary.txt", r"out-update\.log:proved and submitted in ([\d.]+)s")
    _, upd_fp = record(f"{RUN2}/summary.txt", r"proof 2, light-client update .*? wall=(\d+)s peak_footprint=(\d+)MB")
    threads, = record(f"{RUN2}/prove.log", r"RAYON_NUM_THREADS=(\d+)")
    upd_s, upd_fp = Decimal(upd_s), int(upd_fp)

    # Hand records of the outbound provers.
    r1 = c.find(readme("v4-update-1"), None, None,
                r"blocks\s+(\d+)\.\.(\d+) of the team's public demo chain \((\d+) blocks,.*?(\d+) GB, in-process CPU "
                r"prover, (\d+) threads\).*?(\d+) segments \(po2 \d+\),\s+([\d.]+) s of proving, peak footprint ([\d,]+) MB",
                "v4-update-1 README", "first last blocks gb threads segments seconds peak", re.S)
    r2 = c.find(readme("v4-update-2"), None, None,
                r"blocks\s+(\d+)\.\.(\d+) of the team's public demo chain \((\d+) blocks,.*?\s+(\d+) GB, in-process CPU "
                r"prover, (\d+) threads\).*?(\d+) segments \(po2 \d+\), ([\d,.]+) s of proving, peak footprint ([\d,]+) MB",
                "v4-update-2 README", "first last blocks gb threads segments seconds peak", re.S)
    for r in (r1, r2):
        if r:
            c.same(r["blocks"], r["last"].value() - r["first"].value() + 1, "its block range")
    w1 = c.find(readme("v4-update-1"), None, None,
                r"\(ubuntu-24\.04, (\d+) CPUs,\s+(\d+) GB, swap added\), public run \d+: Groth16 in ([\d.]+) s",
                "v4-update-1 README wrap", "cpus gb seconds", re.S)
    w2 = c.find(readme("v4-update-2"), None, None, r"public run \d+: Groth16 in ([\d.]+) s", "v4-update-2 README wrap",
                "seconds")
    rel = c.find(readme("v4-release-1"), None, None,
                 r"(\d+) threads\) with `public-demo/prove/prove-release-rc3\.sh`: ([\d,]+) user\s+cycles, (\d+) segment, "
                 r"([\d.]+) s of proving, peak footprint ([\d,]+) MB", "v4-release-1 README", "threads cycles segments seconds peak", re.S)
    relw = c.find(readme("v4-release-1"), None, None, r"public run \d+: Groth16 in ([\d.]+) s", "v4-release-1 README wrap",
                  "seconds")
    rb2 = c.find(RUNBOOK, None, r"^\| T2 exit 2 released", r"run \d+, ([\d.]+) s\)", "RUNBOOK second release wrap", "seconds")
    v5 = c.find(readme("v5-update-1"), None, None, r"([\d,.]+) s of proving, peak footprint ([\d,]+) MB",
                "v5-update-1 README", "seconds peak", re.S)
    cu = c.find(CATCHUP, None, None,
                r"^\| LEZ blocks \| (\d+)\.\.(\d+) \((\d+) blocks, .*?\| (\d+)\.\.(\d+) \((\d+) blocks,", "catch-up blocks",
                "first1 last1 blocks1 first2 last2 blocks2", re.M)
    if cu:
        c.same(cu["blocks1"], cu["last1"].value() - cu["first1"].value() + 1, "its block range")
        c.same(cu["blocks2"], cu["last2"].value() - cu["first2"].value() + 1, "its block range")
    ct = c.find(CATCHUP, None, r"^\| proving time \|", r"\| ([\d,.]+) s \(\d+ h \d+ min\) \| ([\d,.]+) s \(\d+ min\) \|",
                "catch-up proving time", "first second")
    cp = c.find(CATCHUP, None, r"^\| prover \|", r"the second machine \((\d+) GB desktop\).*\(Apple M4, (\d+) GB\)",
                "catch-up machines", "gb1 gb2")
    pol = c.find(POL_NOTE, None, None, r"([\d.]+)M user cycles, padded", "PoL note cycles", "mcycles")
    polt = c.find(POL_NOTE, None, r"^\| Succinct prove \|", r"\*\*([\d,]+) s ", "PoL note time", "seconds")
    polm = c.find(POL_NOTE, None, r"^\| Peak memory \|", r"\*\*([\d.]+) GB\*\* RSS", "PoL note memory", "gb")
    polth = c.find(POL_NOTE, None, r"^- (\d+) threads, segment po2", r"^- (\d+) threads", "PoL note threads", "threads")

    # OPERATORS §7.
    op = "7. Compute resources"
    f = c.find(OPERATORS, op, r"^\| Light-client update, private path \|",
               r"\| ([\d,.]+) s, ([\d,]+) MB peak, Apple M4 (\d+) GB, (\d+) threads, CPU prover \|",
               "OPERATORS §7 light-client update", "seconds peak gb threads")
    if f:
        c.same(f["seconds"], upd_s, f"{RUN2}/summary.txt")
        c.same(f["peak"], upd_fp, f"{RUN2}/summary.txt")
        c.same(f["threads"], int(threads), f"{RUN2}/prove.log RAYON_NUM_THREADS")
    f = c.find(OPERATORS, op, r"^\| Outbound update \(G2-lite\) \|",
               r"(\d+) blocks ([\d,.]+) s / ([\d,]+) MB; (\d+) blocks ([\d,.]+) s / ([\d,]+) MB \((\d+) GB M4\); (\d+) blocks "
               r"([\d,.]+) s on an (\d+) GB desktop", "OPERATORS §7 outbound update",
               "blocks1 s1 mb1 blocks2 s2 mb2 gb blocks3 s3 gb3")
    if f and r1 and r2:
        for k, r in (("1", r1), ("2", r2)):
            c.same_doc(f["blocks" + k], r["blocks"])
            c.same_doc(f["s" + k], r["seconds"])
            c.same_doc(f["mb" + k], r["peak"])
        c.same_doc(f["gb"], r2["gb"])
        if cu and ct and cp:
            c.same_doc(f["blocks3"], cu["blocks1"])
            c.same_doc(f["s3"], ct["first"])
            c.same_doc(f["gb3"], cp["gb1"])
    f = c.find(OPERATORS, op, r"^\| Release proof \(G3\) \|", r"\| ([\d.]+) s, ([\d,]+) MB \|", "OPERATORS §7 release proof",
               "seconds peak")
    if f and rel:
        c.same_doc(f["seconds"], rel["seconds"])
        c.same_doc(f["peak"], rel["peak"])
    f = c.find(OPERATORS, op, r"^\| Groth16 wrap \|",
               r"([\d.]+) s per update, (\d+) s per release, GitHub-hosted x86 runner \((\d+) CPUs, (\d+) GB\)",
               "OPERATORS §7 wrap", "update release cpus gb")
    if f and w1 and w2 and relw:
        c.same_doc(f["update"], w1["seconds"])
        c.same_doc(f["update"], w2["seconds"])
        c.same(f["release"], relw["seconds"].value(), "v4-release-1 README", rounded=True)
        if rb2:
            c.same(f["release"], rb2["seconds"].value(), "RUNBOOK (second release)", rounded=True)
        c.same_doc(f["cpus"], w1["cpus"])
        c.same_doc(f["gb"], w1["gb"])
    for row, label in ((r"^\| Light-client follower \(public path\) \|", "OPERATORS §7 follower"),
                       (r"^\| Claim relay, settlement service \|", "OPERATORS §7 relay and settlement")):
        f = c.find(OPERATORS, op, row, r"^\| [^|]+ \| ([^|]*?)(?: \(| \|)", label, "measured")
        c.text_is(f and f["measured"], "not measured", "no record in the tree", "12 s, 80 MB")

    # DESIGN §4 and §12.1 P6.
    f = c.find(DESIGN, "4. Outbound", r"\*\*\(1\) Sepolia \+ the public demo chain, vault v4",
               r"update 1 over LEZ blocks (\d+)\.\.(\d+) \((\d+) segments, ([\d.]+) s, peak footprint ([\d,]+) MB on the "
               r"(\d+) GB Apple M4, CPU, (\d+) threads\), .*; update 2 over (\d+)\.\.(\d+) \((\d+) segments, ([\d,.]+) s, "
               r"([\d,]+) MB\)", "DESIGN §4 v4 provers", "first1 last1 seg1 s1 mb1 gb threads first2 last2 seg2 s2 mb2")
    if f and r1 and r2:
        for k, r in (("1", r1), ("2", r2)):
            c.same_doc(f["first" + k], r["first"])
            c.same_doc(f["last" + k], r["last"])
            c.same_doc(f["seg" + k], r["segments"])
            c.same_doc(f["s" + k], r["seconds"])
            c.same_doc(f["mb" + k], r["peak"])
        c.same_doc(f["gb"], r1["gb"])
        c.same_doc(f["threads"], r1["threads"])
    f = c.find(DESIGN, "4. Outbound", r"^   - \*\*Cost evidence:\*\*",
               r"one PoL check is ([\d.]+)M user cycles and took \*\*([\d,]+) s\*\* to prove on the test machine, (\d+) threads, "
               r"([\d.]+) GB", "DESIGN §4 PoL", "mcycles seconds threads gb")
    if f and pol and polt and polm and polth:
        c.same_doc(f["mcycles"], pol["mcycles"])
        c.same_doc(f["seconds"], polt["seconds"])
        c.same_doc(f["threads"], polth["threads"])
        c.same_doc(f["gb"], polm["gb"])
    f = c.find(DESIGN, "4. Outbound", r"^3\. \*\*Release, G3",
               r"proved in ([\d.]+) s \(([\d,]+) user cycles, ([\d,]+) MB\), wrapped in ([\d.]+) s", "DESIGN §4 release proof",
               "seconds cycles peak wrap")
    if f and rel and relw:
        c.same_doc(f["seconds"], rel["seconds"])
        c.same_doc(f["cycles"], rel["cycles"])
        c.same_doc(f["peak"], rel["peak"])
        c.same_doc(f["wrap"], relw["seconds"])
    f = c.find(DESIGN, "4. Outbound", r"^   - \*\*[\d.]+K user cycles, \d+ segment\*\*", r"\*\*([\d.]+)K user cycles, (\d+) segment\*\*",
               "DESIGN §4 release cycles", "kcycles segments")
    if f and rel:
        c.same(f["kcycles"], rel["cycles"].value() / 1000, "v4-release-1 README")
        c.same_doc(f["segments"], rel["segments"])
    f = c.find(DESIGN, "4. Outbound", r"Measured 2026-11-15: [\d.]+ s for each v4 update",
               r"\(ubuntu-24\.04, (\d+) CPUs, (\d+) GB, swap added\).*Measured 2026-11-15: ([\d.]+) s for each v4 update, "
               r"([\d.]+) s and ([\d.]+) s for releases", "DESIGN §4 wrap", "cpus gb update release1 release2")
    if f and w1 and w2 and relw:
        c.same_doc(f["cpus"], w1["cpus"])
        c.same_doc(f["gb"], w1["gb"])
        c.same_doc(f["update"], w1["seconds"])
        c.same_doc(f["update"], w2["seconds"])
        c.same_doc(f["release1"], relw["seconds"])
        c.same_doc(f["release2"], rb2 and rb2["seconds"])
    rc1 = c.find(DESIGN, "9.0 ", r"^\| \*\*Finality update, real Sepolia data \(509/512\), PROVED",
                 r"\*\*([\d,.]+) s, peak footprint ([\d,]+) MB\*\*", "DESIGN §9.0 rc1 update (P6)", "seconds peak")
    p6 = c.find(DESIGN, "12.1 ", r"^\| P6 \|",
                r"Light-client update ([\d,.]+) s, ([\d,]+) MB \(rc1\); ([\d,.]+) s, ([\d,]+) MB \(rc3\); G2-lite update "
                r"([\d,.]+) s / ([\d,]+) MB \((\d+) blocks\) and ([\d,.]+) s / ([\d,]+) MB \((\d+) blocks\), wrap ([\d.]+) s "
                r"\(§4\); an (\d+) GB desktop ([\d,.]+) s for (\d+) blocks .*PoL check ([\d,]+) s", "DESIGN §12.1 P6",
                "rc1_s rc1_mb rc3_s rc3_mb s1 mb1 b1 s2 mb2 b2 wrap gb3 s3 b3 pol")
    if p6:
        c.same_doc(p6["rc1_s"], rc1 and rc1["seconds"])
        c.same_doc(p6["rc1_mb"], rc1 and rc1["peak"])
        c.same(p6["rc3_s"], upd_s, f"{RUN2}/summary.txt")
        c.same(p6["rc3_mb"], upd_fp, f"{RUN2}/summary.txt")
        if r1 and r2:
            for k, r in (("1", r1), ("2", r2)):
                c.same_doc(p6["s" + k], r["seconds"])
                c.same_doc(p6["mb" + k], r["peak"])
                c.same_doc(p6["b" + k], r["blocks"])
        c.same_doc(p6["wrap"], w1 and w1["seconds"])
        if cu and ct and cp:
            c.same_doc(p6["gb3"], cp["gb1"])
            c.same_doc(p6["s3"], ct["first"])
            c.same_doc(p6["b3"], cu["blocks1"])
        c.same_doc(p6["pol"], polt and polt["seconds"])

    # The users' and the proposal's rounded copies.
    f = c.find(USERS, "Bridge back to Ethereum", None, r"`outbound_host release --prove`, about (\d+) s and (\d+) GB\)",
               "USERS release proof", "seconds gb")
    if f and rel:
        c.same(f["seconds"], rel["seconds"].value(), "v4-release-1 README", rounded=True)
        c.same(f["gb"], rel["peak"].value() / 1000, "v4-release-1 README", rounded=True)
    f = c.find(COMMITTED, "7. Cost estimate", None,
               r"The release proof is ([\d,]+) user cycles .*?proved in ([\d.]+) s at ([\d,]+) MB",
               "COMMITTED-AMOUNTS §7 release proof", "cycles seconds peak", re.S)
    if f and rel:
        c.same_doc(f["cycles"], rel["cycles"])
        c.same_doc(f["seconds"], rel["seconds"])
        c.same_doc(f["peak"], rel["peak"])
    for rel_ in PROPOSAL_COPIES:
        f = c.find(rel_, None, r"^- \*\*Release proof\*\*", r"([\d.]+)K cycles, proved in ([\d.]+) s",
                   f"{rel_} release proof", "kcycles seconds")
        if f and rel:
            c.same(f["kcycles"], rel["cycles"].value() / 1000, "v4-release-1 README")
            c.same_doc(f["seconds"], rel["seconds"])
        f = c.find(rel_, None, r"^- \*\*Catch-up is a liveness risk\.\*\*",
                   r"took (\d+) h (\d+) min on CPU.*\((\d+) blocks in (\d+) h (\d+) min on the (\d+) GB one, (\d+) in (\d+) "
                   r"min on a (\d+) GB one", f"{rel_} catch-up", "v5_h v5_m b1 h1 m1 gb1 b2 m2 gb2")
        if f and v5 and cu and ct and cp:
            v5_min = int((v5["seconds"].value() / 60).quantize(Decimal(1), rounding=ROUND_HALF_UP))
            c.same(f["v5_h"], v5_min // 60, "v5-update-1 README")
            c.same(f["v5_m"], v5_min % 60, "v5-update-1 README")
            m1 = int((ct["first"].value() / 60).quantize(Decimal(1), rounding=ROUND_HALF_UP))
            c.same(f["h1"], m1 // 60, "catch-up README")
            c.same(f["m1"], m1 % 60, "catch-up README")
            c.same(f["m2"], ct["second"].value() / 60, "catch-up README", rounded=True)
            c.same_doc(f["b1"], cu["blocks1"])
            c.same_doc(f["b2"], cu["blocks2"])
            c.same_doc(f["gb1"], cp["gb1"])
            c.same_doc(f["gb2"], cp["gb2"])
        f = c.find(rel_, None, r"^\| Finality update on the older path",
                   r"about (\d+) h and ([\d.]+) GB of CPU", f"{rel_} private update", "hours gb")
        if f:
            c.same(f["hours"], upd_s / 3600, f"{RUN2}/summary.txt", rounded=True)
            c.same(f["gb"], Decimal(upd_fp) / 1000, f"{RUN2}/summary.txt")


# --------------------------------------------------------------------------------------------- P7

def p7_slots(c):
    """The state a deposit, an update and a release add, as the documents state it, is what the vault writes."""
    g = vault_growth()
    f = c.find(DESIGN, "6.2 ", r"^- \*\*State growth per steady deposit:\*\*",
               r"(\d+) new slots \(`(\w+)\[\w+\]`, `(\w+)\[\w+\]`\)", "DESIGN §6.2 state growth", "count first second")
    if f:
        c.same(f["count"], len(g["deposit"]), f"{VAULT} (new keys written per deposit)")
        c.text_is(f["first"], f["first"].text if f["first"].text in g["deposit"] else "(not written per deposit)",
                  f"{VAULT} {g['deposit']}", f["first"].text + "X")
        c.text_is(f["second"], f["second"].text if f["second"].text in g["deposit"] else "(not written per deposit)",
                  f"{VAULT} {g['deposit']}", f["second"].text + "X")
        c.holds(f["first"].text != f["second"].text, f["first"].label, "the two slots are the same")
    f = c.find(GAS_NOTE, "4. Design", r"^\*\*Per-deposit new slots, steady state",
               r"steady state: (\d+)\*\*, `(\w+)\[\w+\]` and `(\w+)\[\w+\]`", "research §4 new slots", "count first second")
    if f:
        c.same(f["count"], len(g["deposit"]), f"{VAULT} (new keys written per deposit)")
        for k in ("first", "second"):
            c.text_is(f[k], f[k].text if f[k].text in g["deposit"] else "(not written per deposit)",
                      f"{VAULT} {g['deposit']}", f[k].text + "X")
        c.holds(f["first"].text != f["second"].text, f["first"].label, "the two slots are the same")
    f = c.find(GAS_NOTE, "4. Design", r"^- `\w+` adds \d+ new slot per update",
               r"`(\w+)` adds (\d+) new slot per update; `(\w+)` and a fresh recipient's balance add (\d+) per release",
               "research §4 update and release", "update_map update_count release_map release_count")
    if f:
        c.text_is(f["update_map"], g["update"][0] if len(g["update"]) == 1 else str(g["update"]),
                  f"{VAULT} update", "g2State")
        c.same(f["update_count"], len(g["update"]), f"{VAULT} update")
        c.text_is(f["release_map"], g["release"][0] if len(g["release"]) == 1 else str(g["release"]),
                  f"{VAULT} release", "exitRootTime")
        c.same(f["release_count"], len(g["release"]) + 1, f"{VAULT} release, plus the recipient's token balance")
    f = c.find(GAS_NOTE, "4. Design", r"^- `filled\[h\]` the first time", r"\((\d+) times ever\)", "research §4 tree levels",
               "levels")
    c.same(f and f["levels"], tree_depth(), f"{TREE} DEPTH")


def p7_recorded_diffs(c):
    """The storage diffs recorded on the replayed Sepolia deposits are what the vault's code predicts, and the
    research note states them."""
    ams = replay("amsterdam")
    steady = len(vault_growth()["deposit"])
    vault = rpc_txs()["createBridgeVault"]["contract"].lower()
    rows = c.find_all(DEPLOYMENTS, "Sepolia DEMO vault v1",
                      r"^\| (\d) \| [^|]+ \| ([\d,.]+ \w+) \| (\d+) \| `0x[0-9a-f]+` \| `0x[0-9a-f]{64}` \|",
                      "DEPLOYMENTS v1 deposit (P7)", "n amount leaf", "n", re.M)
    seen, level, counters, new = set(), set(), set(), {}
    for n in sorted(rows, key=int):
        amount, leaf = rows[n]["amount"].text, int(rows[n]["leaf"].text)
        if (leaf + 1) & leaf == 0:
            level.add(int(n))
        if amount not in seen:
            counters.add(int(n))
            seen.add(amount)
        diff = ams[f"deposit{n}_{'ETH' if amount.endswith('ETH') else 'dUSDC'}"]["diff"]
        new[int(n)] = (diff["newSlots"], diff["perAddr"].get(vault, [0, 0, 0]), diff["changedSlots"])
    for n, (total, (vnew, vchanged, _), _changed) in new.items():
        if n != 1:
            predicted = steady + (n in level) + (n in counters)
            c.holds(vnew == predicted, f"out-amsterdam.json deposit {n}",
                    f"{vnew} new vault slots, the code predicts {predicted}")
    f = c.find(GAS_NOTE, "3b. ", r"^- Deposits \d+–\d+ each created",
               r"Deposits (\d+)–(\d+) each created (\d+) new slots: the (\d+) steady ones plus (\d+) for a one-off reason, "
               r"a first-touched tree level \(deposits (\d+) and (\d+)\) or a first-used `counters` entry \(deposits (\d+) "
               r"and (\d+)\)\. Deposit (\d+), the vault's first, created (\d+): (\d+) in the vault and (\d+) in the token",
               "research §3b new slots",
               "lo hi each steady oneoff level1 level2 counters1 counters2 first first_total first_vault first_token")
    if f:
        lo, hi = int(f["lo"].text), int(f["hi"].text)
        first = int(f["first"].text)
        c.used(f["lo"], f["hi"], f["first"], f["level1"], f["level2"], f["counters1"], f["counters2"])
        c.holds(sorted(new) == sorted(set(range(lo, hi + 1)) | {first}),
                ", ".join(f[k].label for k in ("lo", "hi", "first")),
                f"deposits {lo}–{hi} and {first} are not the deposits recorded ({sorted(new)})")
        for n in range(lo, hi + 1):
            if n in new:
                c.same(f["each"], new[n][0], f"out-amsterdam.json deposit {n}")
        c.same(f["steady"], steady, f"{VAULT} (new keys written per deposit)")
        c.same(f["oneoff"], f["each"].value() - steady, "the deposits' new slots less the steady ones")
        for k in ("level1", "level2"):
            c.holds(int(f[k].text) in level, f[k].label, f"deposit {f[k].text} does not first reach a tree level")
        for k in ("counters1", "counters2"):
            c.holds(int(f[k].text) in counters - level, f[k].label,
                    f"deposit {f[k].text} is not the first of its amount (or also reaches a level)")
        c.holds(first not in range(lo, hi + 1), f["first"].label, "the first deposit is also in the range")
        if first in new:
            total, (vnew, _, _), _ = new[first]
            c.same(f["first_total"], total, f"out-amsterdam.json deposit {first}")
            c.same(f["first_vault"], vnew, f"out-amsterdam.json deposit {first} (vault)")
            c.same(f["first_token"], total - vnew, f"out-amsterdam.json deposit {first} (token)")
    f = c.find(GAS_NOTE, "4. Design", r"^\*\*Per-deposit changed slots:\*\*",
               r"changed slots:\*\* (\d+) in the vault .* and (\d+) in the token", "research §4 changed slots", "vault token")
    if f:
        for n, (total, (vnew, vchanged, _), changed) in new.items():
            if n != 1 and str(n) in rows and not rows[str(n)]["amount"].text.endswith("ETH"):
                c.same(f["vault"], vchanged, f"out-amsterdam.json deposit {n} (vault)")
                c.same(f["token"], changed - vchanged, f"out-amsterdam.json deposit {n} (token)")
    f = c.find(GAS_NOTE, "1. ", r"^\| Deposit 2 \(", r"\((\d+) new, (\d+) changed slots\)", "research §1 deposit 2 slots",
               "new changed")
    if f:
        d = ams["deposit2_dUSDC"]["diff"]
        c.same(f["new"], d["newSlots"], "out-amsterdam.json deposit2")
        c.same(f["changed"], d["changedSlots"], "out-amsterdam.json deposit2")
    f = c.find(GAS_NOTE, "1. ", r"^\| `approve` / `setCapWeight`", r"\((\d+) new slot each\)", "research §1 approve slots",
               "new")
    if f:
        for name in ("approve", "setCapWeight_dUSDC", "setCapWeight_ETH"):
            c.same(f["new"], ams[name]["diff"]["newSlots"], f"out-amsterdam.json {name}")


def p7_slot_cost(c):
    """The cost of a new slot and the share it takes of a deposit are the arithmetic of the EIP figures, and the
    per-slot model reproduces the recorded receipts."""
    osaka, ams = replay("osaka"), replay("amsterdam")
    cpsb = c.find(GAS_NOTE, "1. ", r"It sets `CPSB = ", r"`CPSB = (\d+)`", "research CPSB", "cpsb")
    slot = c.find(GAS_NOTE, "1. ", r"^  - A new storage slot costs", r"costs (\d+) × (\d+) = \*\*([\d,]+) state gas\*\*",
                  "research new-slot state gas", "bytes cpsb state")
    model_new = c.find(GAS_NOTE, "1. ", r"^\| New storage slot \(cold\) \|",
                       r"\| ([\d,]+) \| ([\d,]+) \(([\d,]+) state \+ ([\d,]+) execution\) \| \+([\d,]+) \|",
                       "research model new slot", "osaka amsterdam state exec diff")
    model_changed = c.find(GAS_NOTE, "1. ", r"^\| Changed slot \(cold\) \|", r"\| ([\d,]+) \| ([\d,]+) \| \+([\d,]+) \|",
                           "research model changed slot", "osaka amsterdam diff")
    model_intr = c.find(GAS_NOTE, "1. ", r"^\| Intrinsic \|", r"\| \u2212([\d,]+) \|", "research model intrinsic", "diff")
    if slot and cpsb:
        c.same_doc(slot["cpsb"], cpsb["cpsb"])
        c.same(slot["state"], slot["bytes"].value() * cpsb["cpsb"].value(), "64 × CPSB")
    if model_new and slot:
        c.same_doc(model_new["state"], slot["state"])
        c.same(model_new["amsterdam"], model_new["state"].value() + model_new["exec"].value(), "state + execution")
        c.same(model_new["diff"], model_new["amsterdam"].value() - model_new["osaka"].value(), "Amsterdam − Osaka")
    if model_changed:
        c.same(model_changed["diff"], model_changed["amsterdam"].value() - model_changed["osaka"].value(),
               "Amsterdam − Osaka")
    if model_new and model_changed and model_intr:
        nd, cd, intr = model_new["diff"].value(), model_changed["diff"].value(), model_intr["diff"].value()
        f = c.find(GAS_NOTE, "1. ", r"^\| `approve` / `setCapWeight`",
                   r"([\d,]+) \u2212 ([\d,]+) = ([\d,]+) \| ([\d,]+) exactly \| (\d+) \|", "research model approve",
                   "new intrinsic predicted actual residual")
        if f:
            c.same_doc(f["new"], model_new["diff"])
            c.same_doc(f["intrinsic"], model_intr["diff"])
            c.same(f["predicted"], nd - intr, "the model")
            for name in ("approve", "setCapWeight_dUSDC", "setCapWeight_ETH"):
                c.same(f["actual"], ams[name]["localGas"] - osaka[name]["localGas"], f"replays of {name}")
            c.same(f["residual"], f["actual"].value() - f["predicted"].value(), "actual − predicted")
        f = c.find(GAS_NOTE, "1. ", r"^\| Deposit 2 \(", r"\| ([\d,]+) \| ([\d,]+) \| ([\d,]+) \(", "research model deposit 2",
                   "predicted actual residual")
        d = ams["deposit2_dUSDC"]["diff"]
        if f:
            c.same(f["predicted"], d["newSlots"] * nd + d["changedSlots"] * cd - intr, "the model on deposit 2's diff")
            c.same(f["actual"], ams["deposit2_dUSDC"]["localGas"] - osaka["deposit2_dUSDC"]["localGas"],
                   "replays of deposit 2")
            c.same(f["residual"], f["actual"].value() - f["predicted"].value(), "actual − predicted")
    steady_idx = 2  # research §3a's first steady deposit (#2); p3_replay checks the row names it
    on_osaka, on_ams = deposits("osaka", True)[steady_idx], deposits("amsterdam", True)[steady_idx]
    n_slots = len(vault_growth()["deposit"])
    f = c.find(GAS_NOTE, "4. Design", r"^- The \d+ new slots cost",
               r"The (\d+) new slots cost ([\d,]+) of ([\d,]+) gas under Osaka \((\d+)%\), and ([\d,]+) of ([\d,]+) under "
               r"Amsterdam \((\d+)%\)", "research §4 slot share", "count osaka_gas osaka_total osaka_pct ams_gas ams_total ams_pct")
    if f and model_new:
        c.same(f["count"], n_slots, f"{VAULT} (new keys written per deposit)")
        c.same(f["osaka_gas"], n_slots * model_new["osaka"].value(), "slots × the model's Osaka new slot")
        c.same(f["osaka_total"], on_osaka, "deps-osaka-true.json #2")
        c.same(f["osaka_pct"], f["osaka_gas"].value() * 100 / on_osaka, "its own figures", rounded=True)
        c.same(f["ams_gas"], n_slots * model_new["amsterdam"].value(), "slots × the model's Amsterdam new slot")
        c.same(f["ams_total"], on_ams, "deps-amsterdam-true.json #2")
        c.same(f["ams_pct"], f["ams_gas"].value() * 100 / on_ams, "its own figures", rounded=True)
    f = c.find(DESIGN, "6.2 ", r"^  - \*\*EIP-8037:\*\*",
               r"costs ([\d,]+) state gas plus ([\d,]+) execution; code costs ([\d,]+) gas per byte", "DESIGN §6.2 EIP-8037",
               "state exec cpsb")
    if f and model_new and cpsb:
        c.same_doc(f["state"], model_new["state"])
        c.same_doc(f["exec"], model_new["exec"])
        c.same_doc(f["cpsb"], cpsb["cpsb"])
    # The two options for less state growth: (A) a ring of roots writes an existing slot instead of a new one,
    # (B) drops commitmentUsed. (A) is the model's arithmetic; (B)'s derivation is not written down, so DESIGN's
    # copy is checked against the note only.
    a = c.find(GAS_NOTE, "4. Design", r"^  - Saves about [\d.]+k per deposit \(about \d+%\) under Amsterdam",
               r"Saves about ([\d.]+)k per deposit \(about (\d+)%\) under Amsterdam, about (\d+)k under Osaka",
               "research §4 option A", "kgas pct osaka")
    b = c.find(GAS_NOTE, "4. Design", r"^  - Saves about \d+k per deposit \(about \d+%\)\.$",
               r"Saves about (\d+)k per deposit \(about (\d+)%\)", "research §4 option B", "kgas pct")
    if a and model_new and model_changed:
        c.same(a["kgas"], (model_new["amsterdam"].value() - model_changed["amsterdam"].value()) / 1000,
               "the model's Amsterdam new slot − changed slot")
        c.same(a["pct"], a["kgas"].value() * 100000 / on_ams, "its saving over deps-amsterdam-true.json #2", rounded=True)
        c.same(a["osaka"], (model_new["osaka"].value() - model_changed["osaka"].value()) / 1000,
               "the model's Osaka new slot − changed slot", rounded=True)
    if b:
        c.same(b["pct"], b["kgas"].value() * 100000 / on_ams, "its saving over deps-amsterdam-true.json #2", rounded=True)
    da = c.find(DESIGN, "6.2 ", r"^  - \(A\) a ring of recent roots", r"about \u2212(\d+)k per deposit under Glamsterdam",
                "DESIGN §6.2 option A", "kgas")
    db = c.find(DESIGN, "6.2 ", r"^  - \(B\) move the duplicate-commitment check", r"into G2: about \u2212(\d+)k",
                "DESIGN §6.2 option B", "kgas")
    if da and a:
        c.used(a["kgas"])
        c.same(da["kgas"], a["kgas"].value(), f"{a['kgas'].label} ({GAS_NOTE})", rounded=True)
    c.same_doc(db and db["kgas"], b and b["kgas"])
    f = c.find(DESIGN, "6.2 ", r"^- \*\*State growth per steady deposit:\*\*", r"Under Glamsterdam they are (\d+)% of a deposit's gas",
               "DESIGN §6.2 slot share", "pct")
    if f and model_new:
        c.same(f["pct"], n_slots * model_new["amsterdam"].value() * 100 / on_ams, "research model and deps-amsterdam-true.json",
               rounded=True)


def p7_projection(c):
    """DESIGN §6.2a: the slots, state bytes and one-time gas at 1M and 10M deposits and releases are the
    vault's writes times the EIP figures; the bounded tree levels follow the tree's rule; the LEZ accounts are
    the bridge program's writes, and the light client's anchor size and the fee rule are docs/LC-COSTS.md's."""
    g = vault_growth()
    vault_src = strip_comments(read(VAULT))
    lez = strip_comments(read(BRIDGE_PROGRAM))
    mark, = record(BRIDGE_PROGRAM, r"const MARK: \[u8; (\d+)\] = \[1\];")
    mark = int(mark)
    sec = "6.2a "
    million = (1_000_000, 10_000_000)
    rfp = "RFP-022 P7 (1M and 10M operations)"

    slot = c.find(GAS_NOTE, "1. ", r"^  - A new storage slot costs", r"costs (\d+) × \d+ = \*\*[\d,]+ state gas\*\*",
                  "research new-slot bytes (P7 projection)", "bytes")
    model = c.find(GAS_NOTE, "1. ", r"^\| New storage slot \(cold\) \|", r"^\| [^|]+ \| ([\d,]+) \| ([\d,]+) \(",
                   "research model new slot (P7 projection)", "osaka amsterdam")
    rel_research = c.find(GAS_NOTE, "4. Design", r"^- `\w+` adds \d+ new slot per update",
                          r"a fresh recipient's balance add (\d+) per release", "research §4 release slots (P7 projection)",
                          "count")
    intro = c.find(DESIGN, sec, r"^This is arithmetic from the code",
                   r"A new slot costs ([\d,]+) gas under mainnet rules and ([\d,]+) under Glamsterdam, and EIP-8037 counts "
                   r"it as (\d+) state bytes", "DESIGN §6.2a slot cost", "osaka amsterdam bytes")
    if intro and model and slot:
        c.same_doc(intro["osaka"], model["osaka"])
        c.same_doc(intro["amsterdam"], model["amsterdam"])
        c.same_doc(intro["bytes"], slot["bytes"])

    # The Ethereum table: columns are 1M and 10M deposits, then 1M and 10M releases.
    head = c.find(DESIGN, sec, r"^\| Operations \|",
                  r"^\| Operations \| ([\d,]+) deposits \| ([\d,]+) deposits \| ([\d,]+) releases \| ([\d,]+) releases \|$",
                  "DESIGN §6.2a columns", "d1 d2 r1 r2")
    if head:
        for k, n in (("d1", million[0]), ("d2", million[1]), ("r1", million[0]), ("r2", million[1])):
            c.same(head[k], n, rfp)
    four = r"\| ([\d,.]+){u} \| ([\d,.]+){u} \| ([\d,.]+){u} \| ([\d,.]+){u} \|$"
    slots = c.find(DESIGN, sec, r"^\| New slots \(",
                   r"a deposit (\d+): `(\w+)`, `(\w+)`; a release (\d+): `(\w+)`\) " + four.format(u=""),
                   "DESIGN §6.2a new slots", "dep_each dep_a dep_b rel_each rel_a d1 d2 r1 r2")
    if slots:
        c.same(slots["dep_each"], len(g["deposit"]), f"{VAULT} (new keys written per deposit)")
        c.same(slots["rel_each"], len(g["release"]), f"{VAULT} (new keys written per release)")
        for k, op in (("dep_a", "deposit"), ("dep_b", "deposit"), ("rel_a", "release")):
            c.text_is(slots[k], slots[k].text if slots[k].text in g[op] else f"(not written per {op})",
                      f"{VAULT} {g[op]}", slots[k].text + "X")
        c.holds(slots["dep_a"].text != slots["dep_b"].text, slots["dep_a"].label, "the two slots are the same")
    count = {}
    if head and slots:
        for k, each in (("d1", "dep_each"), ("d2", "dep_each"), ("r1", "rel_each"), ("r2", "rel_each")):
            count[k] = head[k].value() * slots[each].value()
            c.same(slots[k], count[k], f"{head[k].label} × {slots[each].label}")
    sb = c.find(DESIGN, sec, r"^\| State bytes \(", r"\((\d+) a slot\) " + four.format(u=""), "DESIGN §6.2a state bytes",
                "bytes d1 d2 r1 r2")
    if sb:
        c.same_doc(sb["bytes"], slot and slot["bytes"])
        for k in count:
            c.same(sb[k], count[k] * sb["bytes"].value(), f"the new slots × {sb['bytes'].label}")
    for row, name, label in ((r"^\| One-time gas, mainnet rules ", "osaka", "DESIGN §6.2a gas, mainnet rules"),
                             (r"^\| One-time gas, Glamsterdam ", "amsterdam", "DESIGN §6.2a gas, Glamsterdam")):
        f = c.find(DESIGN, sec, row, r"\(([\d,]+) a slot\) " + four.format(u=" billion"), label, "per_slot d1 d2 r1 r2")
        if f:
            c.same_doc(f["per_slot"], intro and intro[name])
            for k in count:
                c.same(f[k], count[k] * f["per_slot"].value() / 10**9, f"the new slots × {f['per_slot'].label}, in billions")

    # The bullets under it.
    f = c.find(DESIGN, sec, r"^- \*\*A release to an address with no balance",
               r"(\d+) more slot per release at the same gas, so up to ([\d,]+) and ([\d,]+) slots for that many releases",
               "DESIGN §6.2a fresh recipient", "more n1 n2")
    if f and rel_research:
        c.same(f["more"], rel_research["count"].value() - len(g["release"]),
               f"{rel_research['count'].label} less the vault's own slot")
        for k, n in (("n1", million[0]), ("n2", million[1])):
            c.same(f[k], n * (len(g["release"]) + f["more"].value()), f"{rfp} × (the vault's slot + {f['more'].label})")
    f = c.find(DESIGN, sec, r"^- \*\*Updates:\*\*",
               r"adds (\d+) slot \(`(\w+)`\), however many exits it records, so at most one per exit: at most ([\d,]+) and "
               r"([\d,]+) slots for that many exits", "DESIGN §6.2a updates", "count name n1 n2")
    if f:
        c.same(f["count"], len(g["update"]), f"{VAULT} update")
        c.text_is(f["name"], g["update"][0] if len(g["update"]) == 1 else str(g["update"]), f"{VAULT} update", "g2State")
        for k, n in (("n1", million[0]), ("n2", million[1])):
            c.same(f[k], n * len(g["update"]), f"{rfp} exits × {f['count'].label}")
    c.holds("if (n != 0) exitRootTime[root] = " in vault_src, "DESIGN §6.2a updates: count",
            f"{VAULT} no longer writes exitRootTime once per update with exits")
    f = c.find(DESIGN, sec, r"^- \*\*A failsafe reclaim\*\*", r"adds (\d+) slot \(`(\w+)`\)", "DESIGN §6.2a reclaim", "count name")
    if f:
        c.same(f["count"], len(g["reclaim"]), f"{VAULT} reclaim")
        c.text_is(f["name"], g["reclaim"][0] if len(g["reclaim"]) == 1 else str(g["reclaim"]), f"{VAULT} reclaim",
                  "releaseNullifierSpent")
    f = c.find(DESIGN, sec, r"^- \*\*Bounded:\*\*",
               r"(\d+) by ([\d,]+) entries, (\d+) by ([\d,]+), and (\d+) at most", "DESIGN §6.2a tree levels",
               "levels1 n1 levels2 n2 depth")
    if f:
        for lv, k, n in (("levels1", "n1", million[0]), ("levels2", "n2", million[1])):
            c.same(f[k], n, rfp)
            # A level h is first written when the count reaches 2^h (the slot `filled[tz]`, tz the trailing zeros
            # of the new count), so n entries have written one level per power of two up to n.
            c.same(f[lv], int(f[k].value()).bit_length(), f"the powers of two up to {f[k].label}")
        c.same(f["depth"], tree_depth(), f"{TREE} DEPTH")
    trees = re.findall(r"^\s*Sha256IncrementalTree\.Tree internal (\w+);", vault_src, re.M)
    c.holds(len(trees) == 2, "DESIGN §6.2a tree levels: levels1", f"{VAULT} has {len(trees)} trees ({trees}), not two")
    c.holds("t.filled[tz] = filledNode;" in vault_src, "DESIGN §6.2a tree levels: levels1",
            f"{VAULT} _insert no longer writes filled[tz]")

    # LEZ.
    lhead = c.find(DESIGN, sec, r"^\| LEZ state \|", r"\| At ([\d,]+) operations \| At ([\d,]+) operations \|$",
                   "DESIGN §6.2a LEZ columns", "n1 n2")
    if lhead:
        c.same(lhead["n1"], million[0], rfp)
        c.same(lhead["n2"], million[1], rfp)
    f = c.find(DESIGN, sec, r"^\| Nullifier accounts ",
               r"`SpendClaim` writes `MARK`, (\d+) byte\) \| one per claim \| ([\d,]+) accounts, ([\d,]+) bytes \| ([\d,]+) "
               r"accounts, ([\d,]+) bytes \|$", "DESIGN §6.2a nullifier accounts", "mark a1 b1 a2 b2")
    if f:
        c.same(f["mark"], mark, f"{BRIDGE_PROGRAM} MARK")
        for a, b, n in (("a1", "b1", million[0]), ("a2", "b2", million[1])):
            c.same(f[a], n, f"{rfp}, one account per claim")
            c.same(f[b], n * mark, f"{rfp} × {f['mark'].label}")
    spend = re.search(r"Effect::SpendClaim => \{\s*assert!\(input\.pre_state\.is_empty\(\), [^;]+;\s*"
                      r"Response::set_state\(ActorState::from\(MARK\.to_vec\(\)\)\)\s*\}", lez)
    c.holds(spend is not None, "DESIGN §6.2a nullifier accounts: mark",
            f"{BRIDGE_PROGRAM} SpendClaim no longer writes MARK into a new account")
    sends = len(re.findall(r"\.send\(effect\(nullifier_seed\(&nullifier\), &program, Effect::SpendClaim\)\)", lez))
    c.holds(sends == 2, "DESIGN §6.2a nullifier accounts: a1", f"{BRIDGE_PROGRAM}: {sends} claim paths spend a nullifier, not 2")
    f = c.find(DESIGN, sec, r"^\| Root accounts, ",
               r"`RecordRoot` writes `MARK`, (\d+) byte\) \| .* \| at most ([\d,]+) bytes \| at most ([\d,]+) bytes \|$",
               "DESIGN §6.2a root accounts", "mark b1 b2")
    if f:
        c.same(f["mark"], mark, f"{BRIDGE_PROGRAM} MARK")
        c.same(f["b1"], million[0] * mark, f"{rfp} deposits × {f['mark'].label}")
        c.same(f["b2"], million[1] * mark, f"{rfp} deposits × {f['mark'].label}")
    c.holds("Effect::RecordRoot => Response::set_state(ActorState::from(MARK.to_vec()))," in lez,
            "DESIGN §6.2a root accounts: mark", f"{BRIDGE_PROGRAM} RecordRoot no longer writes MARK")
    f = c.find(DESIGN, sec, r"^\| Burns \|", r"\| (\d+) \| (\d+) \|$", "DESIGN §6.2a burns", "n1 n2")
    fns = list(re.finditer(r"\bfn burn_notice\s*\(", lez))
    burn = body_at(lez, fns[0].end()) if len(fns) == 1 else None
    if burn is None:
        raise AssertionError(f"{BRIDGE_PROGRAM}: fn burn_notice found {len(fns)} times")
    new_accounts = len(re.findall(r"\beffect\(|with_pda_seeds|\.send", burn))
    if f:
        c.same(f["n1"], new_accounts, f"{BRIDGE_PROGRAM} burn_notice (messages to new accounts)")
        c.same(f["n2"], new_accounts, f"{BRIDGE_PROGRAM} burn_notice (messages to new accounts)")
    anchor = c.find(LC_COSTS, "P7: state growth", None, r"one anchor record per update that moves the finalized header "
                    r"\((\d+) bytes on Gloas", "docs/LC-COSTS.md P7 anchor", "bytes")
    f = c.find(DESIGN, sec, r"^- On the light-client routes", r"one anchor record per update, (\d+) bytes on Gloas",
               "DESIGN §6.2a anchor", "bytes")
    c.same_doc(f and f["bytes"], anchor and anchor["bytes"])
    lc = read(LC_COSTS)
    for phrase in ("we found no charge for state held", "without the LEZ state's per-account overhead, which we have not measured"):
        c.holds(phrase in lc, "DESIGN §6.2a LEZ storage cost", f"{LC_COSTS} no longer says {phrase!r}")
    c.holds(re.search(r"\*\*LEZ storage cost: not measured\.\*\*", c.doc(DESIGN)) is not None, "DESIGN §6.2a LEZ storage cost",
            "DESIGN §6.2a no longer says the LEZ storage cost is not measured")


# A number in a document's text: not part of a name, a path, a version or a section reference (v5, rc3, §6.2,
# EIP-8037, run1-20261114, x86).
NUMBER = re.compile(r"(?<![\w§.\-/`^])\d(?:[\d,]*\d)?(?:\.\d+)?")


def unchecked_numbers(c, rel, heading):
    """The numbers in the body of the section under `heading` that no figure `c` compared covers."""
    text = read(rel)
    lo, hi = section_span(text, heading)
    spans = [(f.start, f.end) for f in c.figures if f.rel == rel]
    out, pos = [], lo
    for line in text[lo:hi].splitlines(keepends=True):
        if not line.startswith("#"):
            for m in NUMBER.finditer(line):
                s, e = pos + m.start(), pos + m.end()
                if not any(a <= s and e <= b for a, b in spans):
                    out.append(f"{m.group()!r} in {line.strip()[:70]!r}")
        pos += len(line)
    return out


# --------------------------------------------------------------------------------------------- tests

class BridgeCosts(unittest.TestCase):
    maxDiff = None

    def assert_checked(self, fn):
        """No problem on the tree; every figure the check compared is caught when changed in memory."""
        c = run_check(fn)
        self.assertEqual(c.problems, [], "\n".join(c.problems))
        self.assertTrue(c.figures, "the check compared no figure")
        by_place = {}
        for fig in c.figures:
            by_place.setdefault((fig.rel, fig.start, fig.end), []).append(fig)
        missed = []
        for figs in by_place.values():
            fig = figs[0]
            labels = {f.label for f in figs}
            problems = run_check(fn, edited(fig)).problems
            if not any(lbl in p for p in problems for lbl in labels):
                missed.append(f"{fig.label} ({fig.rel}: {fig.text!r} -> {fig.mutation!r}): {problems}")
        self.assertEqual(missed, [], "figures a changed copy did not fail:\n" + "\n".join(missed))
        return len(by_place)

    @needs_held_back(STANDIN_PUBLIC, *PROPOSAL_COPIES)
    def test_rfp022_p1_claim_cycles_equal_their_records(self):
        """P1, the cost: every documented cycle count of the claim (DESIGN §3.3, §3.3a, §9.0a, §12.1 P1;
        REQUIREMENTS P1; COMMITTED-AMOUNTS §7; the proposal's table) equals its record: the dry-run logs
        (run1/run2, the CLI fixture) or the research note's table, whose rows are checked by the fee identity
        fee = 8 x cycles + 8 x wire bytes (private: plus LEZ's fixed private charges). The ratios and differences
        stated are their arithmetic. Not covered: no breakdown by component exists in any document (the RFP asks
        for one), and the rc1 run logs behind the research note are not in the tree."""
        self.assert_checked(p1_claim_cycles)

    @needs_held_back(STANDIN_PUBLIC, *PROPOSAL_COPIES)
    def test_rfp022_p1_every_claim_fits_under_the_recorded_budget(self):
        """P1, the budget: the per-transaction cap the documents state (DESIGN §9.0, §9.2, §9.3d; the research
        note) equals `max_gas_exec` in every sequencer fee state the send logs recorded (and inputs.json), every
        recorded claim's metered (and declared) cycles are under it, and the proposal says "fits" for the
        attested claim. Not covered: the cap recorded is rc3's; no claim was measured on v0.4.1."""
        self.assert_checked(p1_budget)

    @needs_held_back(*PROPOSAL_COPIES)
    def test_rfp022_p2_public_update_gas_equals_the_chain_records(self):
        """P2, the extra LEZ-side verification (the light client's updates), public path: DESIGN §9.3b and §9.3c
        and the proposal's row equal the executor measure logs, the send logs' blocks and the wire lengths, and
        each recorded fee (the balance drop) is base fee x cycles + base fee x bytes. Not covered: no RFP-022
        document gives the amortised cost per deposit (docs/LC-COSTS.md gives RFP-021's per-attestation cost)."""
        self.assert_checked(p2_public_update)

    @needs_held_back(STANDIN_PUBLIC)
    def test_rfp022_p2_private_update_and_init_equal_their_records(self):
        """P2, the private update path and Init: DESIGN §9.0a and §12.1 P2 equal run2's summary and logs; Init
        (DESIGN §9.0, §9.2, §12.1 P2) equals the research note's row, checked by its fee identity. Not covered:
        the rc1 update (7,074.7 s, 9,483 MB) has no record in the tree; its copies are checked against §9.0."""
        self.assert_checked(p2_private_update_and_init)

    @needs_held_back(BROADCAST, CATCHUP, *PROPOSAL_COPIES)
    def test_rfp022_p3_sepolia_gas_equals_the_receipts(self):
        """P3, deposits and creation: vault/DEPLOYMENTS.md's v1 and v2 tables and DESIGN §6.2's Sepolia figures
        equal forge's broadcast receipts (gasUsed, block, status); research §3b's hashes and gas equal the RPC
        fetch (txs.json) and its Osaka column the replay. Updates and releases: DESIGN §4, §12.1 P3,
        COMMITTED-AMOUNTS §7 and the proposal equal the receipt READMEs, whose tx and block equal the saved
        receipts in docs/evidence-answers/. Not covered: the saved receipts hold no gasUsed, so the v4 and
        catch-up gas figures rest on hand records."""
        self.assert_checked(p3_receipts)

    def test_rfp022_p3_replayed_gas_equals_the_replay_records(self):
        """P3, mainnet rules and Glamsterdam: "all 18 reproduced" is the replay's count; the deploy and deposit
        figures of DESIGN §6.2 and research §3a equal the replays and the 300-deposit GasMeasure series (the rows
        name the deposits; the "new tree level" ones are checked against the tree's rule); the caps' cost is the
        series' on − off. Not covered: the ETH, update and release rows have no raw record (research §3a says
        its bc-*.json were not kept); DESIGN's copies are checked against the note."""
        self.assert_checked(p3_replay)

    def test_rfp022_p3_groth16_estimate_is_its_arithmetic(self):
        """P3, the extra on-chain verification: "about 229.5k" and "about 230k" are the local Osaka estimate less
        the intrinsic gas, and DESIGN §6.2 copies the note's figures. Not covered: the estimateGas output was not
        saved, so the inputs are document only."""
        self.assert_checked(p3_groth16)

    @needs_held_back(LC_HANDOFF)
    def test_rfp022_p5_stage_figures_equal_their_records(self):
        """P5, the stages the documents give: the finality wait (2 x SLOTS_PER_EPOCH x seconds per slot), the
        G2 depth's hours (k x blocks per slot), the light-client update cadence (lc-handoff.sh's INTERVAL), the
        user's claim proof (run logs), the public claim's send time, the vaults' release delays and v7's window
        (DEPLOYMENTS). The end-to-end tables of DESIGN §6.1b are the next test's. Not covered: "on v5 every two
        to three hours" (docs/rfp/USERS.md) has no record here."""
        self.assert_checked(p5_stages)

    @needs_held_back(CATCHUP, LC_HANDOFF)
    def test_rfp022_p5_latency_tables_equal_their_records(self):
        """P5, the end-to-end tables (DESIGN §6.1b): every stage time of the deposit table (finality from the spec
        constants, the attester's POLL, the follower's INTERVAL, the bridge app's delays, the run logs' claim times)
        and of the redemption table (the receipt READMEs' update and release proofs and wraps, the catch-up README,
        the vaults' delays and v7's window in DEPLOYMENTS, v8's floors in L1SigGate.sol, G2's k from the research
        note) equals its record; every route's total has the terms its stages give, and its result is their sum;
        and every number in §6.1b is one of those figures. Not covered: the stages the table marks "not measured";
        the totals are sums of records from different runs, not a timed run."""
        self.assert_checked(p5_latency)
        self.assertEqual(unchecked_numbers(run_check(p5_latency), DESIGN, "6.1b "), [],
                         "numbers in DESIGN §6.1b that no check compares")

    def test_rfp022_p5_privacy_delay_equals_the_code(self):
        """P5, the privacy-motivated delay: docs/rfp/USERS.md and DESIGN §6.1a give the bridge app's random
        claim and release delays and the small-set warning as delay.rs and plan.rs define them, and every
        constant DESIGN §6.1a names exists in the bridge app's code."""
        self.assert_checked(p5_privacy_delay)

    @needs_held_back(RUNBOOK, f"{RUN2}/prove.log", CATCHUP, *PROPOSAL_COPIES)
    def test_rfp022_p6_operator_resources_equal_their_records(self):
        """P6: OPERATORS.md §7, DESIGN §4 and §12.1 P6, USERS.md, COMMITTED-AMOUNTS §7 and the proposal give the
        time and memory of the light-client updater, the outbound (G2-lite) prover, the release prover, the wrap
        and the PoL check as run2's summary and prove.log, the receipt READMEs, the catch-up README, the RUNBOOK
        and the PoL note record them; the components with no record say "not measured". Not covered: CPU time is
        recorded for no component; RAM is not recorded for the wrap, the follower, the relay or the settlement
        service."""
        self.assert_checked(p6_resources)

    def test_rfp022_p7_per_operation_slots_equal_what_the_vault_writes(self):
        """P7, the growth per operation: the slots DESIGN §6.2 and research §4 say a deposit, an update and a
        release add are the keyed mappings BridgeVault.sol writes under a new key in those functions, and the
        tree's one-off levels are its DEPTH. The projection at 1M and 10M (DESIGN §6.2a) is
        test_rfp022_p7_projection_is_its_arithmetic's."""
        self.assert_checked(p7_slots)
        g = vault_growth()
        self.assertEqual(g["deposit"], ("commitmentUsed", "isDepositRoot"))
        self.assertEqual(g["reclaim"], ("reclaimNullifierSpent",))

    def test_rfp022_p7_recorded_deposit_diffs_match_the_code(self):
        """P7, the growth recorded: the replayed Sepolia deposits' storage diffs (out-amsterdam.json) have the
        new slots the code predicts (2, plus a first-reached tree level or a first-used counter), and research
        §1, §3b and §4 state those counts."""
        self.assert_checked(p7_recorded_diffs)

    def test_rfp022_p7_projection_is_its_arithmetic(self):
        """P7, the projection at 1M and 10M operations (DESIGN §6.2a): the new slots, state bytes and one-time gas
        of deposits and releases are the slots BridgeVault.sol writes times the research note's per-slot figures;
        the fresh recipient's slot, the update's and the reclaim's slot and the tree levels (the powers of two up
        to the count; DEPTH at most) follow the code; on LEZ, one 1-byte account per claim (and per stand-in root)
        is what the bridge program's SpendClaim and RecordRoot write, a burn writes none, and the anchor size and
        the fee rule are docs/LC-COSTS.md P7's; every number in §6.2a is one of those figures. Not covered: it is
        arithmetic, not a measurement; the token holding's size and LEZ's per-account overhead are not measured,
        and LEZ has no storage price to apply."""
        self.assert_checked(p7_projection)
        self.assertEqual(unchecked_numbers(run_check(p7_projection), DESIGN, "6.2a "), [],
                         "numbers in DESIGN §6.2a that no check compares")

    def test_rfp022_p7_slot_cost_is_its_arithmetic(self):
        """P7, the storage cost: a new slot's cost under each rule set is the EIP figures' arithmetic, the
        per-slot model reproduces the replayed receipts (approve, setCapWeight, deposit 2), the share of a
        steady deposit the two new slots take (25% Osaka, 54% Glamsterdam) is that cost over the recorded gas,
        and option (A)'s saving (DESIGN §6.2 "about −98k", research "97.9k", 24%, 17k under Osaka) is the
        model's new slot less a changed one. Option (B)'s 108k is checked as a copy only (no derivation)."""
        self.assert_checked(p7_slot_cost)


if __name__ == "__main__":
    unittest.main()
