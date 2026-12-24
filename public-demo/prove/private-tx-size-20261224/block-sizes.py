# SPDX-License-Identifier: MIT OR Apache-2.0
"""Scan every block of the public Logos testnet (getBlockRange, 50 at a time) and print the blocks over
20,000 bytes; reads only, stdlib only.  block-sizes.py OUT_FILE"""
import json, urllib.request, base64, time, sys
R="https://testnet.lez.logos.co"
def call(m,p):
    b=json.dumps({"jsonrpc":"2.0","id":1,"method":m,"params":p}).encode()
    r=urllib.request.Request(R,b,{"Content-Type":"application/json","User-Agent":"rfp021-size"})
    return json.load(urllib.request.urlopen(r,timeout=60))
last=call("getLastBlockId",[])["result"]
out=open(sys.argv[1],"w")
a=1; step=50; sizes={}
while a<=last:
    b=min(a+step-1,last)
    for t in range(5):
        try:
            res=call("getBlockRange",[a,b])["result"]; break
        except Exception as e:
            time.sleep(3+3*t); res=None
    if res is None:
        print("FAIL",a,b,file=out,flush=True); a=b+1; continue
    for i,blk in enumerate(res):
        n=len(base64.b64decode(blk))
        sizes[n]=sizes.get(n,0)+1
        if n>20000: print("BIG",a+i,n,file=out,flush=True)
    a=b+1; time.sleep(0.15)
top=sorted(sizes.items(),key=lambda x:-x[1])[:8]
print("DONE last",last,"commonest sizes",top,"max",max(sizes),file=out,flush=True)
