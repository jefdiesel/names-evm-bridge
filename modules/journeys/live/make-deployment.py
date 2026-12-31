#!/usr/bin/env python3
"""A deployment file for the app, read from the chains (read-only; needs foundry's `cast`).

  make-deployment.py --name sepolia-v9 --label "bridge v9" --bridge <LEZ program> --config <LEZ config account> \
      --gate 0x… [--desk 0x…] [--genesis-lez-block N] [--lez-rpc URL] [--lez-zone 0x…] > deployment-v9.json

Vault, cfg_id, tokens, amounts, token program and light client come from the bridge's config on LEZ; images, release
delay and verifier from the vault that config names. It stops if the two sides don't name each other. Put the result in
rust-lib/deployments.json (and `default`), or hand it to `use_deployment`: no code changes.
"""
import argparse, json, subprocess, sys, urllib.request

A = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
NET = {"lez_rpc": "https://testnet.lez.logos.co", "zone": "0x52a0e23142834d7fd34215a14622015982d3c0b2e5c0252a74addf9bb6671bcb"}
p = argparse.ArgumentParser()
for k in ("name", "label", "bridge", "config", "gate"): p.add_argument("--" + k, required=True)
p.add_argument("--desk", default=""); p.add_argument("--genesis-lez-block", type=int, default=0)
p.add_argument("--lez-rpc", default=NET["lez_rpc"]); p.add_argument("--lez-zone", default=NET["zone"])
p.add_argument("--settle", action="store_true", help="a payout service pays this bridge's withdrawals out")
p.add_argument("--settle-rpc", default="", help="that service's own address (not the LEZ endpoint)")
p.add_argument("--eth-rpc", default="https://sepolia.rpc.thirdweb.com", help="must serve old state (for the vault's first block)")
a = p.parse_args()

def b58(x):
    n, s = int.from_bytes(x, "big"), ""
    while n: n, r = divmod(n, 58); s = A[r] + s
    return "1" * (len(x) - len(x.lstrip(b"\0"))) + s

def post(url, method, params):
    q = urllib.request.Request(url, json.dumps(dict(jsonrpc="2.0", id=1, method=method, params=params)).encode(), {"content-type": "application/json", "user-agent": "curl/8"})
    r = json.load(urllib.request.urlopen(q, timeout=40))
    if "error" in r: sys.exit(f"{method}: {r['error']}")
    return r["result"]

def call(to, sig, *extra):
    r = subprocess.run(["cast", "call", "--rpc-url", a.eth_rpc, to, sig, *extra], capture_output=True, text=True)
    if r.returncode: sys.exit(f"{sig} on {to}: {r.stderr.strip()[:200]}")
    return r.stdout.split()[0]

acc = post(a.lez_rpc, "getAccount", [a.config])
b = bytes(((acc or {}).get("data") or {}).get("actor_states", {}).get(a.bridge) or b"")
if not b: sys.exit("no bridge config in that account")
o = 0
def take(n):
    global o
    o += n
    if o > len(b): sys.exit("the config is shorter than this layout")
    return b[o - n:o]
u = lambda n: int.from_bytes(take(n), "little")
cfg, vault, chain, lez_chain, zone, token_program = "0x" + take(32).hex(), "0x" + take(20).hex(), u(8), "0x" + take(32).hex(), "0x" + take(32).hex(), b58(take(32))
take(32)
if u(1): take(32)
take(66)
tokens = []
for _ in range(u(4)):
    eth, definition, dec = "0x" + take(20).hex(), b58(take(32)), u(1)
    denoms = [str(u(16)) for _ in range(u(4))]
    take(8 * u(4)); take(8 * u(4)); take(32 + 3)
    symbol = "ETH" if int(eth, 16) == 0 else call(eth, "symbol()(string)").strip('"')
    tokens.append(dict(eth_token=eth, symbol=symbol, decimals=dec, definition=definition, denoms=denoms))
if u(1) != 1: sys.exit("this bridge has no Ethereum light client on LEZ")
attest, instance = b58(take(32)), "0x" + take(32).hex()

if call(vault, "cfgId()(bytes32)") != cfg: sys.exit("the vault names another bridge (cfgId differs)")
if call(a.gate, "VAULT()(address)").lower() != vault: sys.exit("the gate serves another vault")
lo, hi = 1, int(post(a.eth_rpc, "eth_blockNumber", []), 16)
while lo < hi:
    m = (lo + hi) // 2
    if post(a.eth_rpc, "eth_getCode", [vault, hex(m)]) != "0x": hi = m
    else: lo = m + 1
first = str(lo)
print(f"vault {vault} since block {first}; tokens {[t['symbol'] for t in tokens]}", file=sys.stderr)
json.dump(dict(
    name=a.name, label=a.label, network="LEZ 0.4.1 · Logos testnet", chain_id=chain, vault=vault, vault_create_block=lo, desk=a.desk, cfg_id=cfg,
    bridge_program=a.bridge, token_program=token_program, lez_rpc=a.lez_rpc, settle_rpc=a.settle_rpc, lez_network="logos-testnet", lez_protocol="v0.4.1",
    lez_zone_id=a.lez_zone, relay="rpc", attest_program=attest, attest_instance=instance, tokens=tokens,
    notes=["Sepolia is an Ethereum test network and this is the Logos testnet: nothing here has value."],
    release="proof", release_note="Withdrawals back to Ethereum are checked through the committee gate and by proof on Ethereum.",
    release_detail="How: the bridge's updates go through a gate on Ethereum and count after its contest window; release proofs are checked by RISC Zero's verifier.",
    bridge=dict(label=a.label, gate=a.gate, config_account=a.config, min_release_delay=int(call(vault, "minReleaseDelay()(uint64)")), genesis_lez_block=a.genesis_lez_block,
        genesis_g2_state=call(vault, "g2State()(bytes32)", "--block", first), lez_chain_id=lez_chain, zone_id=zone,
        update_image=call(vault, "updateImageId()(bytes32)"), release_image=call(vault, "releaseImageId()(bytes32)"), settle=a.settle)),
    sys.stdout, indent=2, ensure_ascii=False)
print()
