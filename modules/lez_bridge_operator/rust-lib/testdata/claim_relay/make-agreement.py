#!/usr/bin/python3
"""Records what public-demo/relayer/relayer.py decides in the scenarios of its own tests (test_relayer.py), for the
Rust replay in src/relay/agreement.rs: every request's reply and, after it, the records, the windows and the CLI
calls. The fakes are test_relayer.py's (FakeCli, FakeBurnCli, FakeChain), driven through the same steps.

  python3 -I modules/lez_bridge_operator/rust-lib/testdata/claim_relay/make-agreement.py   # from the repository root

Writes agreement.json beside this file. Steps where the port decides differently on purpose (the posting rule:
`stale` instead of `uncertain` + `--release`) carry "deviates": the replay checks the Rust answer given there and
stops comparing that scenario with the Python after it (its own Rust tests cover the rest).
"""
import importlib.util, json, os, shutil, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", "..", "..", "..", ".."))
TMP = tempfile.mkdtemp(prefix="relay-agreement-")
os.environ.update(P=TMP, RELAY_STATE=TMP + "/relay/state.json", RELAY_LOG=TMP + "/relayer.log", RELAY_WALLET=TMP + "/wallet",
                  PAYER="RLYpayer1111111111111111111111111111111111", TOKEN_PROGRAM="TP11111111111111111111111111111111111111111",
                  DAILY_MAX="3", IP_DAILY_MAX="2", MAX_RELAYS="2", IP_DAILY_CHECKS="5", MIN_PAYER_BALANCE="1000", DESK_STATE="",
                  DRY_RUN="0", RELAY_QUEUE="2", MAX_DROPS="2")
spec = importlib.util.spec_from_file_location("relayer", os.path.join(REPO, "public-demo", "relayer", "relayer.py"))
rl = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rl)
os.makedirs(TMP + "/relay", exist_ok=True)
os.makedirs(TMP + "/wallet", exist_ok=True)
rl.RECONCILE_EVERY = 0

TX = "ab" * 100
DAY = 1_800_000_000
MIDNIGHT = DAY - DAY % 86400 + 86400
PAYER = os.environ["PAYER"]
# The Rust settings these runs stand for (relayer.py's test env; STUCK_AFTER 180 s = 12 blocks of 15 s).
BASE = {"payer": PAYER, "daily_max": 3, "ip_daily_max": 2, "max_relays": 2, "ip_daily_checks": 5, "min_payer_balance": 1000,
        "max_drops": 2, "retry_after_s": rl.RETRY_AFTER, "busy_retry_s": rl.BUSY_RETRY, "reconcile_every_s": 0,
        "drop_confirm_blocks": 0, "repost_after_blocks": rl.STUCK_AFTER // 15, "burn_daily_max": 50, "ip_daily_burns": 5,
        "max_tx_bytes": rl.MAX_TX_BYTES, "burns": True, "desk_only": False, "max_reposts": 2, "block_s": 15, "day": DAY}


class FakeChain:
    def __init__(self):
        self.nonces, self.blocks, self.fail = {}, {}, False

    def nonce(self, account):
        if self.fail:
            raise OSError("connection refused")
        return self.nonces.get(account, 0)

    def tx_block(self, h):
        if self.fail:
            raise OSError("connection refused")
        return self.blocks.get(h)

    def land(self, h, block=7):
        self.blocks[h] = block
        self.nonces[PAYER] = self.nonces.get(PAYER, 0) + 1
        self.nonces["Claimer1"] = self.nonces.get("Claimer1", 0) + 1


class FakeCli:
    def __init__(self, chain):
        self.chain, self.calls, self.nf, self.submit_answer, self.check_answer = chain, [], "0x" + "11" * 32, None, None

    def base(self):
        return {"ok": True, "nullifier": self.nf, "commitment": "0x" + "cc" * 32, "claimer": "Claimer1", "leaf_index": 3,
                "gas_limit": 190210, "max_fee": "1700000", "cycles": 152168, "payer_balance": "100000000",
                "payer_nonce": str(self.chain.nonces.get(PAYER, 0)), "claimer_nonce": str(self.chain.nonces.get("Claimer1", 0))}

    def __call__(self, tx, submit):
        self.calls.append(submit)
        if not submit and self.check_answer:
            return self.check_answer
        if submit:
            return self.submit_answer or dict(self.base(), tx_hash=self.hash())
        return self.base()

    def hash(self):
        return "e" + self.nf[3:66]


class FakeBurnCli:
    def __init__(self, chain):
        self.chain, self.calls, self.exit, self.submit_answer, self.check_answer = chain, [], "0x" + "e1" * 32, None, None

    def base(self):
        return {"ok": True, "kind": "burn", "exit_commitment": self.exit, "burner": "Claimer1", "eth_token": "0x" + "00" * 20,
                "denom": "10000000000000000", "gas_limit": 120000, "max_fee": "1700000", "cycles": 90000, "payer_balance": "100000000",
                "payer_nonce": str(self.chain.nonces.get(PAYER, 0)), "burner_nonce": str(self.chain.nonces.get("Claimer1", 0))}

    def __call__(self, tx, submit, kind="claim"):
        self.calls.append(submit)
        if not submit and self.check_answer:
            return self.check_answer
        if submit:
            return self.submit_answer or dict(self.base(), tx_hash=self.hash())
        return self.base()

    def hash(self):
        return "b" + self.exit[3:66]


def body(check_only=False, tx=TX):
    return json.dumps({"tx": tx, "check_only": check_only})


class Run:
    """One scenario: fresh state and fakes; each step runs on relayer.py and is written down with its result."""

    def __init__(self, name, **settings):
        self.name, self.steps, self.settings = name, [], dict(BASE, **settings)
        self.state = {"nullifiers": {}, "window": {"relayed": [], "ips": {}, "burned": []}, "ipkeys": {}, "inflight": None}
        self.chain = FakeChain()
        self.cli, self.bcli = FakeCli(self.chain), FakeBurnCli(self.chain)
        rl._last_reconcile[0] = 0.0
        rl.DESK_STATE, rl.DROP_CONFIRM = "", 0
        rl.BURN_DAILY_MAX, rl.IP_DAILY_BURNS = self.settings["burn_daily_max"], self.settings["ip_daily_burns"]
        self.deviated = False
        RUNS.append(self)

    def proj(self):
        s = self.state
        recs = {k: {"status": g["status"], "relays": g.get("relays", 1), "drops": g.get("drops", 0), "tx_hash": g.get("tx_hash"),
                    "txs": g.get("txs", []), "block": g.get("block"), "tagged": "ip_tag" in g} for k, g in s["nullifiers"].items()}
        ips = s["window"]["ips"].values()
        return {"records": recs, "inflight": s["inflight"], "relayed": len(s["window"]["relayed"]),
                "burned": len(s["window"].get("burned", [])),
                "clients": sorted([len(e.get("c", [])), len(e.get("r", [])), len(e.get("b", []))] for e in ips),
                "ipkeys": len(s["ipkeys"]), "calls": list(self.cli.calls), "burn_calls": list(self.bcli.calls)}

    def note(self, step):
        self.steps.append(step)

    # fakes and settings
    def cli_set(self, **kw):
        for k, v in kw.items():
            setattr(self.cli, k, v)
        self.note(dict(op="cli", **kw))

    def bcli_set(self, **kw):
        for k, v in kw.items():
            setattr(self.bcli, k, v)
        self.note(dict(op="burn_cli", **kw))

    def nonces(self, **kw):
        self.chain.nonces.update(kw)
        self.note({"op": "nonces", "set": kw})

    def block(self, h, n):
        self.chain.blocks[h] = n
        self.note({"op": "block", "hash": h, "block": n})

    def land(self, h, block=7):
        self.chain.land(h, block)
        self.note({"op": "land", "hash": h, "block": block})

    def fail(self, on):
        self.chain.fail = on
        self.note({"op": "fail", "on": on})

    def desk_state(self, on):
        rl.DESK_STATE = "/nonexistent" if on else ""
        self.note({"op": "desk_only", "on": on})

    def drop_confirm(self, seconds, blocks):
        rl.DROP_CONFIRM = seconds
        self.note({"op": "set", "drop_confirm_blocks": blocks})

    # requests
    def go(self, b=None, ip="1.2.3.4", now=DAY, desk=(), deviates=None, rust=None):
        out = rl.handle(body() if b is None else b, ip, self.state, now=now, cli=self.cli, desk=lambda: set(desk), chain=self.chain)
        self._req("handle", b, ip, now, out, deviates, rust, desk=list(desk))
        return out

    def burn(self, b=None, ip="1.2.3.4", now=DAY, deviates=None, rust=None):
        out = rl.handle_burn(body() if b is None else b, ip, self.state, now=now, cli=self.bcli, chain=self.chain)
        self._req("burn", b, ip, now, out, deviates, rust)
        return out

    def prune(self, now):
        rl.prune(self.state, now)
        self.note({"op": "prune", "now": now, "after": self.proj()})

    def _req(self, op, b, ip, now, out, deviates, rust, desk=None):
        step = {"op": op, "body": body() if b is None else b, "ip": ip, "now": now, "expect": out, "after": self.proj()}
        if desk is not None:
            step["desk"] = desk
        if deviates:
            step["deviates"], step["rust_expect"] = deviates, rust
        self.note(step)


RUNS = []
# ---------------------------------------------------------------- the scenarios (test_relayer.py, in its order)

r = Run("relays_once_per_nullifier")
r.go()
r.land(r.cli.hash())
r.go(now=DAY + 10)

r = Run("one_retry_when_the_first_relayed_claim_did_not_apply")
r.go()
r.land(r.cli.hash())
r.go(now=DAY + rl.RETRY_AFTER - 1)
r.go(now=DAY + rl.RETRY_AFTER + 1)
r.block(r.cli.hash(), 9)
r.nonces(**{PAYER: r.chain.nonces[PAYER] + 1})
r.go(ip="8.8.8.8", now=DAY + 10 * rl.RETRY_AFTER)

r = Run("check_only_signs_nothing")
r.go(body(check_only=True))

r = Run("a_refusal_at_the_check_is_passed_on")
r.cli_set(check_answer={"ok": False, "reason": "stale nonce: rebuild", "retry": True})
r.go()

r = Run("a_refusal_at_submit_frees_the_nullifier_and_the_counters")
r.cli_set(submit_answer={"ok": False, "reason": "stale nonce", "retry": True})
r.go()

r = Run("a_cli_failure_at_submit_is_uncertain_and_blocks_the_nullifier")
r.cli_set(submit_answer={"ok": False, "reason": "relay error: timed out", "retry": True, "cli_failed": True})
r.go()
r.cli_set(submit_answer=None)
r.go(now=DAY + 5)
r.go(now=DAY + rl.STUCK_AFTER + 5, deviates="stale: the same claim may be posted again (the Python waits for --release)",
     rust={"ok": True, "tx_hash": r.cli.hash()})

r = Run("caps_per_client_per_24h_and_overall")
for i in range(2):
    r.cli_set(nf="0x%064x" % (i + 1))
    r.go(now=DAY + i)
    r.land(r.cli.hash())
r.cli_set(nf="0x%064x" % 9)
r.go(now=DAY + 3)
r.go(ip="5.6.7.8", now=DAY + 4)
r.land(r.cli.hash())
r.cli_set(nf="0x%064x" % 10)
r.go(ip="9.9.9.9", now=DAY + 5)
r.go(ip="9.9.9.9", now=DAY + 86401)

r = Run("checks_per_client_are_capped_too")
for _ in range(6):
    r.go(body(check_only=True), ip="7.7.7.7")

r = Run("desk_only_and_the_balance_floor")
r.desk_state(True)
r.go(desk=["0x" + "dd" * 32])
r.go(desk=["0x" + "cc" * 32])
r.land(r.cli.hash())
r.desk_state(False)
r.cli_set(nf="0x" + "22" * 32)
r.cli_set(check_answer=dict(r.cli.base(), nullifier=r.cli.nf, payer_balance="1700500"))
r.go()

r = Run("malformed_requests_never_reach_the_cli")
for b in ["", "{", json.dumps({"tx": 5}), json.dumps({"tx": "zz"}), json.dumps({"tx": "ab" * 9000}), "x" * (rl.MAX_BODY + 1),
          json.dumps(["tx"]), json.dumps({"check_only": True})]:
    r.go(b)

r = Run("m1_a_second_claim_in_the_same_block_is_busy_not_dropped")
r.go()
r.cli_set(nf="0x" + "22" * 32)
r.go(ip="5.6.7.8", now=DAY + 2)
r.land("e" + ("0x" + "11" * 32)[3:66])
r.go(ip="5.6.7.8", now=DAY + 20)

r = Run("a_check_of_another_claim_is_not_busy")
r.go()
r.cli_set(nf="0x" + "22" * 32)
r.go(body(check_only=True), now=DAY + 1)

r = Run("a_dropped_submission_frees_the_deposit_and_its_counters")
r.go()
r.nonces(**{PAYER: 1})
r.go(now=DAY + 20)

r = Run("drop_evidence_must_hold_before_the_slot_is_given_back")
r.drop_confirm(20, 1)
r.go()
r.nonces(**{PAYER: 1})
r.cli_set(nf="0x" + "22" * 32)
r.go(now=DAY + 16)
r.go(now=DAY + 40)

r = Run("the_claimers_own_transaction_drops_it_too_and_drops_are_capped")
for i in range(rl.MAX_DROPS):
    r.go(now=DAY + 100 * i)
    r.nonces(Claimer1=r.chain.nonces.get("Claimer1", 0) + 1)
r.go(now=DAY + 1000)

r = Run("a_failed_chain_read_keeps_it_busy")
r.go()
r.fail(True)
r.cli_set(nf="0x" + "22" * 32)
r.go(now=DAY + 30)

r = Run("a_stuck_submission_unblocks_others")
r.go()
r.cli_set(nf="0x" + "22" * 32)
r.go(now=DAY + rl.STUCK_AFTER - 1)
r.go(now=DAY + rl.STUCK_AFTER + 1)
r.land(r.cli.hash())
r.go(body(check_only=True), now=DAY + rl.STUCK_AFTER + 30)

r = Run("a_lost_send_answer_with_its_hash_is_settled_from_the_chain")
r.cli_set(submit_answer={"ok": False, "reason": "relay error: the sequencer's answer was lost", "retry": False, "uncertain": True,
                     "tx_hash": r.cli.hash(), "detail": "error sending request for url (http://127.0.0.1:3290/)"})
r.go()
r.land(r.cli.hash())
r.go(body(check_only=True), now=DAY + 20)

r = Run("a_lost_answer_without_a_hash_and_only_the_claimer_moved_is_dropped")
r.cli_set(submit_answer={"ok": False, "reason": "relay error: timed out", "retry": True, "cli_failed": True})
r.go()
r.nonces(Claimer1=1)
r.go(body(check_only=True), now=DAY + 20)

r = Run("ipv6_clients_share_a_budget_per_64_and_ipv4_mapped_is_ipv4")
for i in range(2):
    r.cli_set(nf="0x%064x" % (i + 1))
    r.go(ip="2001:db8:1:2::%x" % (i + 1), now=DAY + i)
    r.land(r.cli.hash())
r.cli_set(nf="0x%064x" % 3)
r.go(ip="2001:db8:1:2:ffff::9", now=DAY + 3)
r.go(ip="2001:db8:1:3::1", now=DAY + 4)
r.land(r.cli.hash())
r.cli_set(nf="0x%064x" % 4)
r.go(ip="::ffff:198.51.100.7", now=DAY + 5)
r.land(r.cli.hash())
r.cli_set(nf="0x%064x" % 5)
r.go(ip="198.51.100.7", now=DAY + 6)

r = Run("the_window_rolls_over_24h_not_at_utc_midnight")
t0 = MIDNIGHT - 60
for i in range(3):
    r.cli_set(nf="0x%064x" % (i + 1))
    r.go(ip="10.0.0.%d" % i, now=t0 + i)
    r.land(r.cli.hash())
r.cli_set(nf="0x%064x" % 4)
r.go(ip="10.0.1.1", now=MIDNIGHT + 60)
r.go(ip="10.0.1.1", now=t0 + 86401)

r = Run("prune_drops_old_events_day_keys_and_client_tags")
r.go()
r.land(r.cli.hash())
r.go(body(check_only=True), ip="9.8.7.6", now=DAY + 5)
r.prune(DAY + 3 * 86400)

r = Run("no_address_secret_or_transaction_kept")
marker = "5ec2e7" * 20
tx = "ab" * 50 + marker + "cd" * 50
r.cli_set(check_answer={"ok": False, "reason": "claim refused: 0x%s" % marker, "retry": False,
                    "detail": "error sending request for url (http://127.0.0.1:3290/) " + marker})
r.go(body(tx=tx), ip="203.0.113.77")
r.cli_set(check_answer={"ok": False, "reason": "relay error: error sending request for url (http://127.0.0.1:3290/)", "retry": True})
r.go(body(tx=tx), ip="203.0.113.77")
r.cli_set(check_answer=None)
r.go(body(check_only=True, tx=tx), ip="203.0.113.77")
r.go(body(tx=tx), ip="203.0.113.77")

# ---- burns (BurnRelay: BURN_DAILY_MAX 3, IP_DAILY_BURNS 2)
BURN = {"burn_daily_max": 3, "ip_daily_burns": 2}

r = Run("a_burn_is_checked_relayed_once_and_settled", **BURN)
r.burn()
r.burn(now=DAY + 2)
r.land(r.bcli.hash())
r.burn(now=DAY + 10)

r = Run("burn_caps_are_their_own_and_claims_keep_theirs", **BURN)
for i in range(2):
    r.bcli_set(exit="0x%064x" % (i + 1))
    r.burn(now=DAY + i)
    r.land(r.bcli.hash())
r.bcli_set(exit="0x%064x" % 9)
r.burn(now=DAY + 3)
r.burn(ip="5.6.7.8", now=DAY + 4)
r.land(r.bcli.hash())
r.bcli_set(exit="0x%064x" % 10)
r.burn(ip="9.9.9.9", now=DAY + 5)

r = Run("a_refused_or_dropped_burn_gives_its_slot_back", **BURN)
r.bcli_set(submit_answer={"ok": False, "reason": "stale nonce", "retry": True})
r.burn()
r.bcli_set(submit_answer=None)
r.burn(now=DAY + 1)
r.nonces(Claimer1=5)
r.burn(b=body(check_only=True), now=DAY + 30)
r.burn(now=DAY + 40)

r = Run("a_sender_cannot_loop_dropped_burns_past_its_own_daily_count", **BURN)
for i in range(2):
    r.bcli_set(exit="0x%064x" % (100 + i))
    r.burn(now=DAY + 100 * i)
    r.nonces(Claimer1=r.chain.nonces.get("Claimer1", 0) + 1)
    r.burn(b=body(check_only=True), now=DAY + 100 * i + 30)
r.bcli_set(exit="0x%064x" % 200)
r.burn(now=DAY + 300)
r.burn(ip="5.6.7.8", now=DAY + 301)

r = Run("a_claim_in_flight_makes_a_burn_wait_and_the_reverse", **BURN)
r.go(ip="9.9.9.9")
r.burn(now=DAY + 1)
r.land(r.cli.hash())
r.burn(now=DAY + 20)
r.cli_set(nf="0x" + "22" * 32)
r.go(ip="9.9.9.9", now=DAY + 21)

r = Run("a_check_refusal_and_a_non_burn_answer_are_refused", **BURN)
r.bcli_set(check_answer={"ok": False, "reason": "the burn does not notify this bridge's config", "retry": False})
r.burn()
r.bcli_set(check_answer={"ok": True, "nullifier": "0x" + "11" * 32})
r.burn(now=DAY + 1)

r = Run("the_burn_balance_floor_and_malformed_requests", **BURN)
r.burn(b="{")
r.burn(b=json.dumps({"tx": "zz"}))
r.bcli_set(check_answer=dict(r.bcli.base(), payer_balance="1000"))
r.burn()

out = {"_about": "relayer.py's decisions in its tests' scenarios (make-agreement.py); replayed by src/relay/agreement.rs",
       "tx": TX, "runs": [{"name": x.name, "settings": x.settings, "steps": x.steps} for x in RUNS]}
text = json.dumps(out, indent=1, sort_keys=True) + "\n"
for bad in ("/Users/", "/Volumes/", "/home/", TMP):
    assert bad not in text, bad
with open(os.path.join(HERE, "agreement.json"), "w") as f:
    f.write(text)
shutil.rmtree(TMP, ignore_errors=True)
print("%d scenarios, %d steps" % (len(RUNS), sum(len(x.steps) for x in RUNS)))
