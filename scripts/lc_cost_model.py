#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""RFP-021 cost model: every table of docs/LC-COSTS.md, regenerated from raw numbers.

Inputs (nothing else is read):
  docs/lc-costs-data/raw/lc-public-loop.log   the finality-only follower's log (our public demo chain)
  docs/lc-costs-data/raw/lc-handoff-loop.log  the handoff-capable follower's log (same chain)
  docs/lc-costs-data/inputs.json              every other number, each with a label and its source:
                                              rc3 and LEZ v0.4.1 executor counts, the v0.4.1
                                              participation sweep, constants, private runs

Usage (standard library only, from the repository root):
  python3 -I scripts/lc_cost_model.py            print the tables
  python3 -I scripts/lc_cost_model.py --write    replace the generated blocks of docs/LC-COSTS.md
  python3 -I scripts/lc_cost_model.py --check    exit 1 if docs/LC-COSTS.md is not what --write makes

Tests: scripts/test_lc_cost_model.py.
"""
import json
import math
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "docs", "lc-costs-data")
DOC = os.path.join(ROOT, "docs", "LC-COSTS.md")

# ----------------------------------------------------------------------------------------------
# Parsing

PUBLIC_RE = re.compile(
    r"^(\S+) sent u(\d{8}T\d{6}Z) rc 0 tx (\w+) block (\d+) slot (\d+) -> (\d+) "
    r"\(Sepolia finalized (\d+), signature (\d+), (\d+)/512, (\d+) cycles\) "
    r"balance (\d+) -> (\d+) \(fee (\d+)\)"
)
FINALITY_RE = re.compile(
    r"^(\S+) finality tx (\w+) block (\d+) gas (\d+) fee (\d+) slot (\d+) -> (\d+) updates (\d+) "
    r"next (\S+) \((\d+)/512 signers; (current|NEXT)\) balance (\d+)"
)
PERIOD_RE = re.compile(
    r"^(\S+) period (Begin|Finish) tx (\w+) block (\d+) gas (\d+) fee (\d+)"
    r"(?: \(period update for period (\d+); (\d+)/512 signers\))?"
)


def ts(s):
    """'2026-11-17T18:23:15Z' or '20261117T182248Z' -> Unix seconds (UTC)."""
    import calendar
    import time

    fmt = "%Y-%m-%dT%H:%M:%SZ" if "-" in s else "%Y%m%dT%H%M%SZ"
    return calendar.timegm(time.strptime(s, fmt))


def parse_public(text):
    """Rows of the finality-only follower: one per update it sent."""
    rows = []
    for line in text.splitlines():
        m = PUBLIC_RE.match(line)
        if not m:
            continue
        g = m.groups()
        rows.append(
            {
                "log": "lc-public",
                "kind": "finality",
                "t_sent": ts(g[0]),
                "t_start": ts(g[1]),
                "tx": g[2],
                "block": int(g[3]),
                "slot_from": int(g[4]),
                "slot_to": int(g[5]),
                "finalized": int(g[6]),
                "signature": int(g[7]),
                "signers": int(g[8]),
                "gas": int(g[9]),
                "balance_before": int(g[10]),
                "balance_after": int(g[11]),
                "fee": int(g[12]),
            }
        )
    return rows


def parse_handoff(text):
    """Rows of the handoff-capable follower: finality updates, period Begin and Finish."""
    rows = []
    for line in text.splitlines():
        m = FINALITY_RE.match(line)
        if m:
            g = m.groups()
            rows.append(
                {
                    "log": "lc-handoff",
                    "kind": "rotation" if g[10] == "NEXT" else "finality",
                    "t_sent": ts(g[0]),
                    "tx": g[1],
                    "block": int(g[2]),
                    "gas": int(g[3]),
                    "fee": int(g[4]),
                    "slot_from": int(g[5]),
                    "slot_to": int(g[6]),
                    "updates": int(g[7]),
                    "signers": int(g[9]),
                }
            )
            continue
        m = PERIOD_RE.match(line)
        if m:
            g = m.groups()
            rows.append(
                {
                    "log": "lc-handoff",
                    "kind": "period-" + g[1].lower(),
                    "t_sent": ts(g[0]),
                    "tx": g[2],
                    "block": int(g[3]),
                    "gas": int(g[4]),
                    "fee": int(g[5]),
                    "period": int(g[6]) if g[6] else None,
                    "signers": int(g[7]) if g[7] else None,
                }
            )
    # A Finish carries no signer count in the log: it is its Begin's.
    for i, r in enumerate(rows):
        if r["kind"] == "period-finish" and i > 0 and rows[i - 1]["kind"] == "period-begin":
            r["signers"] = rows[i - 1]["signers"]
            r["period"] = rows[i - 1]["period"]
    return rows


# ----------------------------------------------------------------------------------------------
# Statistics

def nearest_rank(xs, q):
    """The q-quantile by nearest rank (q in (0, 1]): the ceil(q*n)-th smallest value."""
    s = sorted(xs)
    return s[max(1, math.ceil(q * len(s))) - 1]


def summary(xs):
    s = sorted(xs)
    n = len(s)
    med = s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2
    return {"n": n, "min": s[0], "median": med, "p95": nearest_rank(s, 0.95), "max": s[-1]}


def fit(xs, ys):
    """Least squares y = a + b x; returns (a, b, max |residual|)."""
    n = len(xs)
    mx, my = sum(xs) / n, sum(ys) / n
    sxx = sum((x - mx) ** 2 for x in xs)
    b = sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / sxx if sxx else 0.0
    a = my - b * mx
    res = max(abs(y - (a + b * x)) for x, y in zip(xs, ys))
    return a, b, res


# ----------------------------------------------------------------------------------------------
# LEZ's fee (lez/programs/fee/core/src/market.rs at v0.4.0-rc3)

def next_base_fee(base, gas_used, target, damping, lo):
    if gas_used > target:
        dev = min(gas_used - target, target)
        return base + max(1, base * dev // (target * damping))
    if gas_used < target:
        dev = min(target - gas_used, target)
        return max(lo, base - base * dev // (target * damping))
    return base


def wire_bytes(base_bytes, non_signers, per_key):
    return base_bytes + per_key * non_signers


def model_fees(rows, inp):
    """Predict every row's fee: fee = base_exec * gas + base_stor * wire bytes, where the exec base
    fee follows market.rs over the blocks in the logs (blocks not in the logs are assumed below the
    5M target: the only heavy transactions on this chain are these updates) and the storage base fee
    stays at its floor (no block nears 500 KB). Wire bytes = per-image intercept + 98 per missing
    signer, the intercept from the row's own log. Returns [(row, predicted)]."""
    lez = inp["lez"]
    target, d, lo = lez["target_gas_exec"]["v"], lez["d_exec"]["v"], lez["base_fee_exec_min"]["v"]
    stor = lez["base_fee_stor_min"]["v"]
    per_key = lez["witness_bytes_per_non_signer"]["v"]
    gas_by_block = {}
    for r in rows:
        gas_by_block[r["block"]] = gas_by_block.get(r["block"], 0) + r["gas"]
    out = []
    intercepts = wire_intercepts(rows, inp)
    for r in rows:
        prev = gas_by_block.get(r["block"] - 1, 0)
        base = next_base_fee(lo, prev, target, d, lo)
        ns = 512 - r["signers"]
        b = wire_bytes(intercepts[(r["log"], r["kind"])], ns, key_bytes(r, per_key))
        out.append((r, base * r["gas"] + stor * b))
    return out


def key_bytes(row, per_key):
    """Bytes each missing signer adds to a transaction: a period Begin carries no key witnesses."""
    return 0 if row["kind"] == "period-begin" else per_key


def derived_wire(row):
    """A row's wire bytes from its fee, when it paid base fees 8/8 (fee divisible by 8)."""
    return row["fee"] // 8 - row["gas"] if row["fee"] % 8 == 0 else None


def wire_intercepts(rows, inp):
    """Per (log, kind): the wire-byte intercept, from rows at base fees 8/8 (fee % 8 == 0)."""
    per_key = inp["lez"]["witness_bytes_per_non_signer"]["v"]
    seen = {}
    for r in rows:
        if r["fee"] % 8:
            continue
        b = r["fee"] // 8 - r["gas"]
        key = (r["log"], "finality" if r["kind"] == "rotation" else r["kind"])
        seen.setdefault(key, set()).add(b - key_bytes(r, per_key) * (512 - r["signers"]))
    out = {}
    for (log, kind), vals in seen.items():
        out[(log, kind)] = min(vals)
        if kind == "finality":
            out[(log, "rotation")] = min(vals)
    return out


# ----------------------------------------------------------------------------------------------
# Tables

def fmt(x):
    if isinstance(x, float):
        if abs(x) >= 100:
            return f"{x:,.0f}"
        return f"{x:,.2f}"
    if isinstance(x, int):
        return f"{x:,}"
    return str(x)


def table(head, rows, align=None):
    """A Markdown table. align: one of 'l' / 'r' per column (default: the first left, the rest right)."""
    align = align or "l" + "r" * (len(head) - 1)
    out = ["| " + " | ".join(head) + " |", "|" + "|".join("---" if a == "l" else "---:" for a in align) + "|"]
    for r in rows:
        out.append("| " + " | ".join(fmt(c) for c in r) + " |")
    return "\n".join(out)


def load(root=ROOT):
    data = os.path.join(root, "docs", "lc-costs-data")
    with open(os.path.join(data, "inputs.json")) as f:
        inp = json.load(f)
    with open(os.path.join(data, "raw", "lc-public-loop.log")) as f:
        pub = parse_public(f.read())
    with open(os.path.join(data, "raw", "lc-handoff-loop.log")) as f:
        hof = parse_handoff(f.read())
    return inp, pub, hof


def gen_public_stats(inp, pub, hof):
    rows = []
    groups = [
        ("lc-public, finality", [r for r in pub]),
        ("lc-handoff, finality (current committee)", [r for r in hof if r["kind"] == "finality"]),
        ("lc-handoff, rotation (first update by the next committee)", [r for r in hof if r["kind"] == "rotation"]),
        ("lc-handoff, period Begin", [r for r in hof if r["kind"] == "period-begin"]),
        ("lc-handoff, period Finish", [r for r in hof if r["kind"] == "period-finish"]),
    ]
    for name, g in groups:
        if not g:
            continue
        sig = [r["signers"] for r in g if r["signers"] is not None]
        wires = [w for w in (derived_wire(r) for r in g) if w is not None]
        if len(g) < SMALL_N:
            # Too few for percentiles: the raw values, each with its signer count.
            raw = "; ".join(f"{r['gas']:,} gas, fee {r['fee']:,} ({r['signers']}/512)" for r in g)
            rows.append([name, len(g), "raw values: " + raw, "—", "—", "—", "—", "—", ", ".join(f"{w:,}" for w in wires), "—", f"{min(sig)}–{max(sig)}"])
            continue
        gs, fs, ws = summary([r["gas"] for r in g]), summary([r["fee"] for r in g]), summary(wires)
        rows.append([name, gs["n"], gs["min"], gs["median"], gs["p95"], gs["max"], fs["median"], fs["max"], f"{ws['median']:,} (n = {ws['n']})", ws["max"], f"{min(sig)}–{max(sig)}"])
    return table(
        ["Action (public chain, measured)", "n", "gas min", "gas median", "gas p95", "gas max", "fee median", "fee max", "tx bytes median (from the fee)", "tx bytes max (from the fee)", "signers"],
        rows,
    ) + (
        "\n\nGas and fee are logged per transaction. Tx bytes are not read from the chain: they are fee ÷ 8 − gas, so a "
        "row at another base fee (block 27,985, base 9) has none. Groups under "
        f"{SMALL_N} transactions show their raw values, no percentiles."
    )


SMALL_N = 20


def gen_fee_model(inp, pub, hof):
    allrows = pub + hof
    pred = model_fees(allrows, inp)
    exact = sum(1 for r, p in pred if p == r["fee"])
    raised = [(r, p) for r, p in pred if r["fee"] % 8]
    lines = [
        f"- The model reproduces **{exact} of {len(pred)}** logged fees exactly "
        "(`fee = base_exec × gas + base_stor × wire bytes`; base fees from `market.rs`; wire bytes = the image's "
        f"intercept + {inp['lez']['witness_bytes_per_non_signer']['v']} per missing signer, none for a period Begin, which carries no key witnesses).",
    ]
    ic = wire_intercepts(allrows, inp)
    for (log, kind), v in sorted(ic.items()):
        if kind == "rotation":
            continue
        lines.append(f"- Wire-byte intercept (512 signers), {log} {kind}: {v:,} bytes.")
    lines.append(
        f"- This is a CONSISTENCY check, not a measurement of transaction size: the {len([k for k in ic if k[1] != 'rotation'])} "
        "intercepts and the 98-byte slope are taken from these same rows, so the match shows the fee formula, the base-fee "
        "rule and bytes linear in missing signers hold together. The one independent byte count is the sequencer's own "
        "read-back of 27,773 bytes for a 506/512 update on a local chain (`public-demo/prove/public-update-20261117/txlen.log`), "
        "which equals the lc-public intercept + 6 × 98."
    )
    for r, p in raised:
        before = [x for x in allrows if x["block"] == r["block"] - 1]
        lines.append(
            f"- Block {r['block']:,} paid an execution base fee of 9, not 8: block {r['block'] - 1:,} before it carried "
            f"{' and '.join(x['kind'] for x in before)} ({sum(x['gas'] for x in before):,} gas), above the 5M target "
            f"(logged {r['fee']:,}, modelled {p:,})."
        )
    return "\n".join(lines)


def gas_fits(inp, pub, hof):
    out = {}
    for name, g in [("lc-public", pub), ("lc-handoff", [r for r in hof if r["kind"] == "finality"])]:
        xs = [512 - r["signers"] for r in g]
        ys = [r["gas"] for r in g]
        out[name] = fit(xs, ys) + (min(r["signers"] for r in g), max(r["signers"] for r in g), len(g))
    return out


def gen_participation(inp, pub, hof):
    fits = gas_fits(inp, pub, hof)
    cap = inp["lez"]["max_gas_exec"]["v"]
    lines = []
    for name, (a, b, res, lo, hi, n) in fits.items():
        ns_max = math.floor((cap - a) / b)
        lines.append(
            f"- {name} (n = {n}, {lo}–{hi} signers): gas ≈ {a:,.0f} + {b:,.0f} × missing signers "
            f"(largest residual {res:,.0f}); one transaction fits while missing signers ≤ {ns_max} "
            f"(≥ {512 - ns_max} signers) — an extrapolation below {lo} signers."
        )
    for kind, n, lim, how in per_kind_limits(inp, hof):
        lines.append(
            f"- {kind} (lc-handoff, n = {n}): one transaction fits down to about {lim} signers ({how}; too few points for a real fit, "
            "an extrapolation)."
        )
    lines.append(
        "- So a committee handoff needs MORE signers than a finality update: the period Finish (a whole signature check "
        "plus the committee) stops fitting first, and its split at the pairing seam is not built "
        "(`public-demo/prove/finality-split-20261117/README.md`). Below that limit a period update has no public path today, "
        "only the private proof; the once-per-period liveness floor of § P3 holds only above it."
    )
    a, b = fits["lc-handoff"][0], fits["lc-handoff"][1]
    rc3 = {r["signers"]: r for r in inp["executor_sweep"]["rows"]}
    v041 = sweep_v041(inp)
    model_at = [512, 506, 492, 477, 460, 441, 427, 400, 342]
    signers = sorted(set(model_at) | set(v041), reverse=True)

    def one_tx(s):
        """The one-transaction count the path column judges: the v0.4.1 sweep where it ran, else the rc3 model."""
        return (v041[s]["whole"], True) if s in v041 else (a + b * (512 - s), False)

    lowest_fit = min((s for s in v041 if v041[s]["whole"] <= cap), default=None)
    highest_over = max((s for s in signers if one_tx(s)[0] > cap), default=None)
    first_v041 = next((s for s in signers if s in v041), None)
    rows = []
    for s in signers:
        model = a + b * (512 - s) if s in model_at else None
        if s not in model_at:
            lab = "sweep (v0.4.1)"
        elif fits["lc-handoff"][3] <= s <= fits["lc-handoff"][4]:
            lab = "public-chain fit"
        else:
            lab = "fit, extrapolated"
        r3, r4 = rc3.get(s), v041.get(s)
        one3 = r3["one_tx"] if r3 else "—"
        one4 = f"{r4['whole']:,} ({r4['whole'] / cap * 100:.2f}%)" if r4 else "—"
        if r3 or r4:
            left = fmt(r3["begin"] + r3["finish"]) if r3 else "—"
            if not r4:
                right = "—"
            elif s == first_v041:
                # The first row spells the v0.4.1 cell out: the sum, then its two steps.
                right = f"{r4['whole']:,} ({r4['begin']:,} + {r4['finish']:,})"
            else:
                right = f"{r4['begin']:,} + {r4['finish']:,}"
            split = f"{left} / {right}"
        else:
            split = "—"
        g, measured = one_tx(s)
        if g <= cap:
            path = "one transaction"
            if g * 100 >= WITHIN_PCT * cap:
                if not measured:
                    path += " (⚠ within 3% of cap)"
                elif s == lowest_fit:
                    path += f" (**⚠ within 3% of 10M cap; margin {cap - g:,} — cutoff**)"
                else:
                    path += " (**⚠ within 3% of 10M cap**)"
        else:
            path = "two steps (Begin + Finish; over 10M in 1 tx)" if s == highest_over else "two steps (Begin + Finish)"
        rows.append([s, model if model is not None else "—", lab, one3, one4, split, path])
    lines.append("")
    lines.append(
        table(
            ["Signers", "Finality, one tx, handoff image (rc3 model)", "Label", "Finality, one tx, executor rc3 (synthetic)", "Finality, one tx, executor v0.4.1 (synthetic)", "FinalityBegin + FinalityFinish, rc3 / v0.4.1 composed (synthetic)", "Finality path at the 10M cap"],
            rows,
            align="lrlrrrl",
        )
    )
    return "\n".join(lines)


# "Within 3% of the cap": at or above 97% of MAX_GAS_EXEC (9.7M of 10M).
WITHIN_PCT = 97


def sweep_v041(inp):
    """The LEZ v0.4.1 participation sweep by signer count: whole transaction, composed Begin and Finish.
    sweep.rs composes Begin = submitter's actor - FINAL_EXP and Finish = FINAL_EXP + Advance + RecordAnchor,
    so Begin = whole - Finish."""
    sw = inp["v041_sweep"]
    fin = sw["finish"]["v"]
    return {r["signers"]: {"whole": r["whole"], "begin": r["whole"] - fin, "finish": fin} for r in sw["rows"]}


def v041_value(inp, ref):
    """A v0.4.1 number by reference: an entry of v041_executor, or 'sweep/<signers>/<whole|begin|finish>'."""
    if ref.startswith("sweep/"):
        _, n, step = ref.split("/")
        return sweep_v041(inp)[int(n)][step]
    return inp["v041_executor"][ref]["v"]


def per_kind_limits(inp, hof):
    """For the rotation and the period Finish: the lowest signer count at which one transaction still
    fits, from their few public-chain points and the finality slope (and, with two points, their own)."""
    cap = inp["lez"]["max_gas_exec"]["v"]
    b = fit(
        [512 - r["signers"] for r in hof if r["kind"] == "finality"], [r["gas"] for r in hof if r["kind"] == "finality"]
    )[1]
    out = []
    for kind, name in [("rotation", "Rotation (first update by the next committee)"), ("period-finish", "Period Finish")]:
        g = [r for r in hof if r["kind"] == kind]
        if not g:
            continue
        worst = max(g, key=lambda r: r["gas"])
        lim = 512 - ((512 - worst["signers"]) + math.floor((cap - worst["gas"]) / b))
        how = f"from {worst['gas']:,} at {worst['signers']}/512 with the finality slope {b:,.0f}"
        if len(g) >= 2 and len({r["signers"] for r in g}) >= 2:
            a2, b2, _ = fit([512 - r["signers"] for r in g], [r["gas"] for r in g])
            lim2 = 512 - math.floor((cap - a2) / b2)
            how += f"; {lim2} with its own {len(g)}-point slope {b2:,.0f}"
            lim = max(lim, lim2)
        out.append((name, len(g), lim, how))
    return out


def typical(inp, hof):
    """Median gas and fee of the handoff image's finality updates and of its period steps."""
    fin = [r for r in hof if r["kind"] == "finality" and r["fee"] % 8 == 0]
    beg = [r for r in hof if r["kind"] == "period-begin"]
    fin_ = [r for r in hof if r["kind"] == "period-finish"]
    med = lambda rows, k: summary([r[k] for r in rows])["median"]
    return {
        "fin_gas": med(fin, "gas"),
        "fin_fee": med(fin, "fee"),
        "begin_gas": med(beg, "gas"),
        "begin_fee": med(beg, "fee"),
        "finish_gas": med(fin_, "gas"),
        "finish_fee": med(fin_, "fee"),
        "n_fin": len(fin),
        "n_period": len(fin_),
    }


CADENCES = [
    ("every epoch (6.4 min, the fastest finality moves)", 384),
    ("15 min", 900),
    ("30 min (our followers)", 1800),
    ("1 h", 3600),
    ("6 h", 21600),
    ("once per period (27.3 h, liveness floor)", 8192 * 12),
]


def per_day(inp, hof, cadence_s, base_scale=1.0):
    t = typical(inp, hof)
    period_s = inp["chain"]["slots_per_period"]["v"] * inp["chain"]["seconds_per_slot"]["v"]
    fin_per_day = 86400 / cadence_s
    periods_per_day = 86400 / period_s
    gas = fin_per_day * t["fin_gas"] + periods_per_day * (t["begin_gas"] + t["finish_gas"])
    fee = (fin_per_day * t["fin_fee"] + periods_per_day * (t["begin_fee"] + t["finish_fee"])) * base_scale
    return fin_per_day, gas, fee


def gen_cadence(inp, pub, hof):
    t = typical(inp, hof)
    head = ["Cadence", "updates/day", "gas/day", "fee/day at base 8", "fee/month (30 d) at base 8", "fee/month at base 16 (×2, assumed)", "fee/month at base 80 (×10, assumed)"]
    rows = []
    for name, c in CADENCES:
        n, gas, fee = per_day(inp, hof, c)
        rows.append([name, n, gas, fee, fee * 30, fee * 30 * 2, fee * 30 * 10])
    pre = (
        f"Per update, handoff image on our public chain: finality {t['fin_gas']:,.0f} gas, fee {t['fin_fee']:,.0f} (median of "
        f"{t['n_fin']} at base fee 8); each period adds a Begin ({t['begin_gas']:,.0f} gas, fee {t['begin_fee']:,.0f}) and a Finish "
        f"({t['finish_gas']:,.0f} gas, fee {t['finish_fee']:,.0f}), each the MEAN of the {t['n_period']} period updates observed "
        f"({' and '.join(str(r['signers']) for r in hof if r['kind'] == 'period-finish')} signers). The 'once per period' row holds "
        "only while the period Finish fits one transaction (§ P3, participation). Fees are in native LEZ units; the testnet token has no price, "
        "so no currency figure is given. Fees scale linearly with the base fee; ×2 and ×10 are assumptions, not measurements."
    )
    return pre + "\n\n" + table(head, rows)


def gen_amortised(inp, pub, hof):
    stmt = {a["action"]: a["gas"] for a in inp["actions"] if a["action"].startswith(("Statement", "Reference consumer"))}
    lo, hi = min(stmt.values()), max(stmt.values())
    _, gas30, fee30 = per_day(inp, hof, 1800)
    _, gas6, fee6 = per_day(inp, hof, 21600)
    rows = []
    for k in [1, 10, 100, 1000, 10000]:
        rows.append([k, gas30 / k, fee30 / k, gas6 / k, fee6 / k])
    blocks_day = 86400 / inp["chain"]["seconds_per_slot"]["v"]
    log_rows = [[name, 86400 / c, 86400 / c / blocks_day] for name, c in CADENCES]
    return (
        "**These figures hold for STATE statements** (a storage slot, an account field: state persists into every later "
        "anchor). A RECEIPT-LOG statement proves a log only under the anchor of the log's OWN block: an anchor is the "
        "execution block of a finalized header an update recorded, and the consumer gives one header that must hash to it "
        "(`lez-bridge/attest/core/src/inclusion.rs` `AnchorWitness::roots`); there is no header ancestry. So a log is "
        "provable only if its block happens to be an anchor block; every other log is never provable today. Both reference "
        "consumers are log claims. Missing: block ancestry (a header chain from a recorded anchor back to the log's block, "
        "or beacon `block_roots` / `historical_summaries` proofs).\n\n"
        + table(["Cadence", "anchor blocks/day", "share of Sepolia blocks a log can be in (at most)"], log_rows)
        + "\n\n"
        f"Tracking cost per attestation = the day's tracking cost ÷ attestations that day. The attestation's own "
        f"verification is separate and does not amortise: {lo:,}–{hi:,} gas per statement or reference-consumer claim "
        "(local chain, `inputs.json`).\n\n"
        + table(["Attestations/day", "tracking gas each (30 min)", "tracking fee each (30 min, base 8)", "tracking gas each (6 h)", "tracking fee each (6 h, base 8)"], rows)
    )


def gen_latency(inp, pub, hof):
    g0, sps = inp["chain"]["sepolia_genesis_time"]["v"], inp["chain"]["seconds_per_slot"]["v"]
    slot_t = lambda s: g0 + s * sps
    steady = pub  # the finality-only loop ran on its 30-minute interval throughout
    fin_wait = [(r["signature"] - r["finalized"]) * sps for r in steady]
    avail = [r["t_start"] - slot_t(r["signature"]) for r in steady]
    onchain = [r["t_sent"] - r["t_start"] for r in steady]
    advance = [(r["slot_to"] - r["slot_from"]) * sps for r in steady]
    blocks = [(b["block"] - a["block"], b["t_sent"] - a["t_sent"]) for a, b in zip(steady, steady[1:])]
    block_s = sum(t for _, t in blocks) / sum(n for n, _ in blocks)
    rows = []
    for name, xs, what in [
        ("Finality wait: finalized header → signature slot of the update that proves it", fin_wait, "Ethereum"),
        ("Update availability: signature slot → the follower's fetch began (run id)", avail, "beacon node + follower"),
        ("On-chain verification: fetch began → included in a LEZ block (fetch, executor measure, dry run, send)", onchain, "follower + sequencer"),
        ("Cadence: store advance per update (30-min loop, not latency)", advance, "policy"),
    ]:
        s = summary(xs)
        rows.append([name, s["n"], s["min"], s["median"], s["p95"], s["max"], what])
    out = (
        "For a STATE statement (storage slot, account field). A receipt-log statement is provable only when the log's "
        "block is itself a recorded anchor block (§ P3); for any other log there is no latency, it is not provable.\n\n"
        + table(["Part (seconds; lc-public log)", "n", "min", "median", "p95", "max", "Set by"], rows)
    )
    interval = 1800
    fw, av, oc = summary(fin_wait), summary(avail), summary(onchain)
    typ = fw["median"] + interval / 2 + av["median"] + oc["median"] + block_s
    worst = fw["max"] + 31 * sps + interval + av["max"] + oc["max"] + block_s
    out += "\n\n" + table(
        ["End to end at a 30-min cadence (modelled)", "typical (s)", "sum of each part's maximum (s)", "from"],
        [
            ["finality wait (+ up to 31 slots for a state change early in its epoch)", fw["median"], fw["max"] + 31 * sps, "public-chain + spec"],
            ["waiting for the follower's next send", interval / 2, interval, "loop policy"],
            ["update availability", av["median"], av["max"], "public-chain"],
            ["on-chain verification of the update", oc["median"], oc["max"], "public-chain"],
            ["the consumer's statement transaction (one LEZ block)", block_s, block_s, "public-chain block time"],
            ["total", typ, worst, f"{typ / 60:,.1f} min typical, {worst / 60:,.1f} min if every part were at its maximum (not an observed run)"],
        ],
    )
    out += f"\n\nLEZ block time over the run: {block_s:,.1f} s per block (blocks and times of consecutive sends)."
    return out


def gen_storage(inp, pub, hof):
    st = inp["storage"]
    per_upd_gloas = st["anchor_record_bytes_gloas"]["v"]
    per_upd_pre = 2 * st["anchor_record_bytes_pre_gloas"]["v"]
    period_s = inp["chain"]["slots_per_period"]["v"] * inp["chain"]["seconds_per_slot"]["v"]
    rows = []
    for name, c in CADENCES:
        n = 86400 / c
        y1 = n * 365.25
        rows.append([name, y1, y1 * per_upd_gloas, 5 * y1 * per_upd_gloas, 5 * y1 * per_upd_pre])
    jobs_y = 365.25 * 86400 / period_s
    return (
        f"Fixed per instance: config, store ({st['store_bytes_gloas']['v']} bytes). Grows: one anchor record per update that "
        f"moves the finalized header ({per_upd_gloas} bytes on Gloas, {per_upd_pre} before it: two records), never deleted "
        f"(R3). Period jobs: about {jobs_y:,.0f} a year, {st['job_done_bytes']['v']} byte each once done, 0 after `CloseJob`. "
        "Bytes are account data (Borsh), without the LEZ state's per-account overhead, which we have not measured. "
        "The fee schedule (`market.rs`) prices execution gas and transaction bytes; we found no charge for state held.\n\n"
        + table(["Cadence", "anchors/year", "bytes, 1 year (Gloas)", "bytes, 5 years (Gloas)", "bytes, 5 years (pre-Gloas)"], rows)
    )


def gen_p9(inp, pub, hof):
    lines = []
    for name, g in [("lc-public", pub), ("lc-handoff", [r for r in hof if r["kind"] == "finality"])]:
        a, b, _ = fit([512 - r["signers"] for r in g], [r["gas"] for r in g])
        res = [r["gas"] - (a + b * (512 - r["signers"])) for r in g]
        idx = list(range(len(g)))
        _, slope, _ = fit(idx, res)
        lines.append(
            f"- {name}: after removing the signer effect, gas changes by {slope:+,.1f} per update over {len(g)} updates "
            f"(residuals {min(res):+,.0f} to {max(res):+,.0f}); the store kept growing its anchors throughout."
        )
    return "\n".join(lines)


def gen_private(inp, pub, hof):
    rows = []
    for a in inp["actions"]:
        if a.get("proof_s"):
            rows.append([run_name(a), a["proof_s"], a.get("peak_mb", "—"), a["label"], a["src"]])
    lez = inp["lez"]
    v4 = inp["v041_private"]
    pm = inp["private_model"]
    upd = next(a for a in inp["actions"] if run_name(a) == pm["update_run"]["v"])
    clm = next(a for a in inp["actions"] if run_name(a) == pm["claim_run"]["v"])
    x1, y1 = pm["update_cycles"]["v"], upd["proof_s"]
    x0, y0 = pm["claim_cycles"]["v"], clm["proof_s"]
    x = pm["public_path_cycles"]["v"]
    prop = y1 * x / x1
    slope = (y1 - y0) / (x1 - x0)
    two = y0 + slope * (x - x0)
    return (
        table(["Recorded private run (Apple M4 (16 GB), CPU prover, 4 threads)", "seconds", "peak MB", "label", "source"], rows)
        + f"\n\n- Proof size on the private path: every private LEZ transaction carries one succinct receipt of "
        f"{v4['proof_bytes']['v']:,} bytes (LEZ v0.4.1 `PROOF_BYTES`, `market.rs`), measured on all "
        f"{v4['private_txs']['v']:,} private transactions of the public Logos testnet (`public-demo/prove/private-tx-size-20261224/`), "
        f"verified for {lez['private_verify_gas']['v']:,} gas (`PRIVATE_VERIFY_GAS`). rc3 charged a flat "
        f"{lez['private_proof_bytes']['v']:,} + {lez['private_pad_bytes']['v']} bytes instead.\n"
        f"- Modelled, not run: a private update on the public path's cheaper signature check ({x / 1e6:,.2f}M cycles instead "
        f"of {x1 / 1e6:,.2f}M) would take about {prop:,.0f} s (proportional to cycles, no fixed cost) to {two:,.0f} s (a line "
        f"through the two recorded runs, {y0:,.0f} s at {x0 / 1e6:,.2f}M and {y1:,.0f} s at {x1 / 1e6:,.2f}M: a fixed cost of about "
        f"{y0 - slope * x0:,.0f} s plus {slope * 1e6:,.1f} s per million cycles). Two single runs of different programs, no "
        "variance measured: an estimate, not a measurement."
    )


def run_name(a):
    """The name a proved run has in the P4 table (the actions table may name it differently)."""
    return a.get("private_run", a["action"])


def rc3_cell(a):
    """The rc3 cycles = gas cell: gas (a list is joined by ' / '), with any rc3 executor count beside it."""
    gas, ex = a.get("gas"), a.get("exec")
    if isinstance(gas, list):
        return " / ".join(fmt(g) for g in gas)
    if gas is None:
        return f"{ex:,} (exec)" if ex is not None else "— (unmetered: proved)"
    return f"{gas:,} ({ex:,} exec)" if ex is not None else gas


def v041_cell(inp, a):
    """The v0.4.1 executor cell: each [reference, tag] as 'value (tag)', joined by ' / '."""
    if not a.get("v041"):
        return "—"
    return " / ".join(fmt(v041_value(inp, ref)) + (f" ({tag})" if tag else "") for ref, tag in a["v041"])


def gen_actions(inp, pub, hof):
    rows = []
    for a in inp["actions"]:
        rows.append([a["action"], rc3_cell(a), v041_cell(inp, a), a.get("wire", "—"), a.get("proof_s") or "none (public)", a["label"], a.get("cite", a["src"])])
    return table(["Action", "rc3 cycles = gas", "v0.4.1 cycles (executor)", "wire bytes", "proof time (s)", "label", "source"], rows)


def gen_precompile(inp, pub, hof):
    p = inp["precompile"]
    t = typical(inp, hof)
    left = p["old_path_non_curve"]["v"] + p["store_advance"]["v"] + p["anchor_record"]["v"]
    return (
        f"- Old path (unchanged Helios): curve operations are {p['old_path_total']['v'] - p['old_path_non_curve']['v']:,} of "
        f"{p['old_path_total']['v']:,} cycles; the non-curve remainder is {p['old_path_non_curve']['v']:,} (local, `attest-spike`).\n"
        f"- Public path today: {t['fin_gas']:,.0f} gas per finality update (median, public chain). With a BLS12-381 "
        f"precompile, about {left:,} would remain (the non-curve remainder, the store's `Advance` {p['store_advance']['v']:,} "
        f"and one anchor record {p['anchor_record']['v']:,}), plus the committee witness hash and decoding, not measured "
        f"apart: a delta of roughly {t['fin_gas'] - left:,.0f} cycles per update (modelled).\n"
        "- A precompile is reachable only from public transactions: the private path would not gain from it."
    )


def gen_reward(inp, pub, hof):
    r = inp["reward_defaults"]
    sps, spp = inp["chain"]["seconds_per_slot"]["v"], inp["chain"]["slots_per_period"]["v"]
    slots_y = 365.25 * 86400 / sps
    periods_y = slots_y / spp
    pay_y = slots_y * r["rate_num"] / r["rate_den"] + periods_y * r["handoff_bonus"]
    t = typical(inp, hof)
    be = t["fin_fee"] / (r["rate_num"] / r["rate_den"])
    _, _, fee30 = per_day(inp, hof, 1800)
    return (
        f"- Test defaults (`RewardTerms::test_defaults`, OWNER DECISION): {r['rate_num']:,}/{r['rate_den']} per slot, bonus "
        f"{r['handoff_bonus']:,} per period. A pool pays at most {pay_y:,.0f} native units a year whatever the number of "
        f"updates ({slots_y:,.0f} slots, {periods_y:,.1f} periods).\n"
        f"- Break-even: a finality update (median fee {t['fin_fee']:,.0f}) pays for itself after {be:,.1f} slots "
        f"({be * sps / 60:,.1f} min) of advance; the tracking bill at a 30-min cadence is {fee30 * 365.25:,.0f} a year at base fee 8."
    )


def gen_handoff(inp, pub, hof):
    rows = []
    for i, r in enumerate(hof):
        if r["kind"] in ("rotation", "period-begin", "period-finish") and r["block"] > 27000:
            rows.append([r["kind"], r["block"], r["gas"], r["fee"], r["signers"]])
            if r["kind"] == "period-finish" and i + 1 < len(hof):
                n = hof[i + 1]
                rows.append(["finality after it (base fee 9)", n["block"], n["gas"], n["fee"], n["signers"]])
    return table(["Public-chain handoff, period 1416 → 1417 (n = 1)", "LEZ block", "gas", "fee", "signers"], rows)


def gen_snapshot(inp, pub, hof):
    import hashlib

    rows = []
    for name in ("lc-public-loop.log", "lc-handoff-loop.log"):
        with open(os.path.join(DATA, "raw", name), "rb") as f:
            b = f.read()
        lines = b.decode().splitlines()
        rows.append([f"`docs/lc-costs-data/raw/{name}`", len(lines), lines[0][:20], lines[-1][:20], hashlib.sha256(b).hexdigest()[:16] + "…"])
    return table(["Snapshot (read-only copy)", "lines", "first", "last (cut-off)", "sha256"], rows)


SECTIONS = {
    "snapshot": gen_snapshot,
    "actions": gen_actions,
    "public-stats": gen_public_stats,
    "fee-model": gen_fee_model,
    "participation": gen_participation,
    "cadence": gen_cadence,
    "amortised": gen_amortised,
    "latency": gen_latency,
    "storage": gen_storage,
    "p9": gen_p9,
    "private": gen_private,
    "precompile": gen_precompile,
    "handoff": gen_handoff,
    "reward": gen_reward,
}


def render(doc, inp, pub, hof):
    """Replace each `<!-- BEGIN GENERATED name -->…<!-- END GENERATED name -->` block."""
    for name, f in SECTIONS.items():
        pat = re.compile(rf"(<!-- BEGIN GENERATED {re.escape(name)} -->\n).*?(<!-- END GENERATED {re.escape(name)} -->)", re.S)
        if not pat.search(doc):
            raise SystemExit(f"docs/LC-COSTS.md has no generated block '{name}'")
        body = f(inp, pub, hof)
        doc = pat.sub(lambda m: m.group(1) + body + "\n" + m.group(2), doc)
    return doc


def main(argv):
    inp, pub, hof = load()
    if "--write" in argv or "--check" in argv:
        with open(DOC) as f:
            doc = f.read()
        new = render(doc, inp, pub, hof)
        if "--check" in argv:
            if new != doc:
                print("docs/LC-COSTS.md is stale: run python3 -I scripts/lc_cost_model.py --write", file=sys.stderr)
                return 1
            print("docs/LC-COSTS.md is current")
            return 0
        with open(DOC, "w") as f:
            f.write(new)
        print("docs/LC-COSTS.md written")
        return 0
    for name, f in SECTIONS.items():
        print(f"## {name}\n\n{f(inp, pub, hof)}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
