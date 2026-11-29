"""Paired Linux measurements of immutable B38a vs B38b.
Read counters are userspace index reads, not physical I/O. No cold-cache claims.
"""
import hashlib,json,os,platform,statistics,subprocess,tempfile
from pathlib import Path
BINS={n:Path(os.environ["B38_"+n.upper()+"_BIN"]).resolve() for n in ("flat","paged")}
OUT=Path(os.environ["B38_EVIDENCE"]);OUT.mkdir(parents=True,exist_ok=True)
def digest(p):
    with p.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()
def run(kind,args):
    code="""import json,resource,subprocess,sys
p=subprocess.run(sys.argv[1:],check=True,capture_output=True,text=True)
print(json.dumps({"output":p.stdout.strip(),"peak_rss_kib":resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss}))"""
    p=subprocess.run(["python3","-c",code,str(BINS[kind]),*map(str,args)],check=True,capture_output=True,text=True,timeout=240)
    m=json.loads(p.stdout);m.update(dict(x.split("=",1) for x in m["output"].split()[1:]))
    for k in ("count","bytes","slots_read","pages_read","cache_hits","index_pages","logical_bytes_read","queries"):
        if k in m:m[k]=int(m[k])
    for k in ("elapsed_ms","open_ms","point_median_us","point_p95_us"):
        if k in m:m[k]=float(m[k])
    print(kind,json.dumps(m),flush=True)
    return m
results=[]
with tempfile.TemporaryDirectory(prefix="b38b-paired-",dir=os.environ["B38_TMP"]) as tmp:
    root=Path(tmp)
    for count,size in [(100_000,768),(1_000_000,768),(1_000_000,1024)]:
        record={"rows":count,"payload_bytes":size}
        for kind in BINS:
            p=root/kind
            b=run(kind,["build",p,count,size])
            assert b["bytes"]==p.stat().st_size
            record[kind]={"build":b,"sha256":digest(p),"reads":[]}
        # Alternate order; each run independently verifies the full image.
        for trial in range(3):
            for kind in (("flat","paged") if trial%2==0 else ("paged","flat")):
                r=run(kind,["read",root/kind,count,size])
                assert r["queries"]==1026 and r["peak_rss_kib"]<65536
                record[kind]["reads"].append(r)
        for kind in BINS:
            p=root/kind;assert digest(p)==record[kind]["sha256"];p.unlink()
        for kind in BINS:
            reads=record[kind]["reads"]
            record[kind]["median"]={k:statistics.median(r[k] for r in reads) for k in ("peak_rss_kib","open_ms","point_median_us","point_p95_us","logical_bytes_read",("slots_read" if kind=="flat" else "pages_read"))}
        results.append(record)
    for kind in BINS:
        p=root/"a";q=root/"b";run(kind,["build",p,1000,768]);run(kind,["build",q,1000,768]);assert digest(p)==digest(q);p.unlink();q.unlink()
report={"platform":platform.platform(),"cpu_count":os.cpu_count(),"loadavg_end":os.getloadavg(),"binary_sha256":{n:digest(p) for n,p in BINS.items()},"warm_cache_possible":True,"results":results,"repeat_build_1000_identical":True}
(OUT/"paired.json").write_text(json.dumps(report,indent=2)+"\n")
for r in results:
    a,b=r["flat"],r["paged"]
    print("SUMMARY",r["rows"],r["payload_bytes"],"size",a["build"]["bytes"],b["build"]["bytes"],"median",a["median"],b["median"],flush=True)
