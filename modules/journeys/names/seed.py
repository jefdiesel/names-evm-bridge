# seed.py <deployments.json> <positions.json>: (test copy only) made-up receives and send-backs to remove, plan and prove from the Names app
import json,sys,time,hashlib,urllib.request
D={e["name"]:e for e in json.load(open(sys.argv[1]))["deployments"]}; v9=D["sepolia-v9"]; v5=D["bridge-test-network-v5"]
h=lambda t:"0x"+hashlib.sha256(t.encode()).hexdigest()
eth=[t for t in v9["tokens"] if t["symbol"]=="ETH"][0]
tip=json.loads(urllib.request.urlopen(urllib.request.Request(v9["lez_rpc"],json.dumps({"jsonrpc":"2.0","id":1,"method":"getLastBlockId","params":[]}).encode(),{"content-type":"application/json","user-agent":"curl/8"}),timeout=20).read())["result"]
P=sys.argv[2]
try: p=json.load(open(P))
except Exception: p={}
p.setdefault("deposits",[]); p.setdefault("send_backs",[]); now=int(time.time())
A="GWqkbqPGGqR7Vc1mvJ8CZnsJV2k6gmHuK5NcBxVXD4K7"
def dep(name,kind,**k):
    c=h(name); return dict({"id":"dep-"+c[2:14],"eth_token":eth["eth_token"],"symbol":"ETH","denom_index":0,"denom":eth["denoms"][0],"account":A,"account_kind":kind,"commitment":c,"created":now*1000,"source":"wallet","claimed":False,"key_index":3,"derivation":"names-app","nullifier":h("nf"+name),"nullifier_pre_fix":h("pf"+name),"deployment":"sepolia-v9","chain_id":v9["chain_id"],"vault":v9["vault"].lower()},**k)
def sb(name,d,stage,**k):
    e=h(name); return dict({"id":"sb-"+e[2:18],"created":now*1000,"deployment":d["name"],"account":"Public/"+A,"symbol":"ETH","decimals":18,"eth_token":eth["eth_token"],"definition":eth["definition"],"denom_index":0,"denom":eth["denoms"][0],"recipient":"0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed","fee_choice":0,"max_relay_fee":"0","withdraw_fee":"0","key_index":0,"index_key":"x","exit_commitment":e,"release_nullifier":h("rn"+name),"exit_leaf":h("lf"+name),"balance_at_plan":eth["denoms"][0],"scanned_to":tip-40,"words_text":"one two three four","stage":stage},**k)
p["deposits"]+= [dep("press unused","public"),dep("press private","private",receive={"stage":"claimable","text":"Arrived","as_of":now*1000},claim_after=now+5*3600,claim_delay_s=5*3600,claim_anchored_at=now)]
p["send_backs"]+= [sb("press planned",v9,"planned"),sb("press recorded",v9,"recorded",burn_block=tip-60,burn_tx="ab"*32,root=h("root"),root_leaves=1,leaf_index=0),sb("press old",v5,"planned",scanned_to=1000)]
p["removed_deposits"]=[dict(dep("press gone","public"),removed_at=now-9000,removed_code="no_deposit")]
json.dump(p,open(P,"w"),indent=1); print(json.dumps({"tip":tip,"ids":[x["id"] for x in p["deposits"]+p["send_backs"]][-5:]}))
