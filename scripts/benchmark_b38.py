"""Linux RSS and read-I/O experiment. No cold-cache or SQLite speed claims."""
import hashlib,json,os,platform,subprocess,tempfile
from pathlib import Path
BIN=Path(os.environ["B38_BIN"]).resolve()
OUT=Path(os.environ["B38_EVIDENCE"])
OUT.mkdir(parents=True,exist_ok=True)
def run(args):
    # Fresh Python wrapper for independent per-child peak RSS via wait4.
    code="""import json,resource,subprocess,sys
p=subprocess.run(sys.argv[1:],check=True,capture_output=True,text=True)
print(json.dumps({"output":p.stdout.strip(),"peak_rss_kib":resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss}))"""
    p=subprocess.run(["python3","-c",code,str(BIN),*map(str,args)],check=True,capture_output=True,text=True,timeout=240)
    m=json.loads(p.stdout)
    m.update(dict(x.split("=",1) for x in m["output"].split()[1:]))
    for k in ("count","bytes","slots_read","logical_bytes_read","queries"):
        if k in m:m[k]=int(m[k])
    for k in ("elapsed_ms","open_ms","point_median_us","point_p95_us"):
        if k in m:m[k]=float(m[k])
    print(json.dumps(m),flush=True)
    return m
def digest(p):
    with p.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()
results=[]
with tempfile.TemporaryDirectory(prefix="b38-bench-",dir=os.environ["B38_TMP"]) as tmp:
    root=Path(tmp)
    scenarios=[(1_000_000,1024)] if os.environ.get("B38_LARGE_ONLY")=="1" else [(100_000,768),(1_000_000,768)]
    for count,size in scenarios:
        p=root/"rows.bin"
        build=run(["build",p,count,size])
        assert build["bytes"]==p.stat().st_size
        sha=digest(p)
        readings=[run(["read",p,count,size]) for _ in range(3)]
        assert digest(p)==sha
        # 1024 point reads, one miss, one 256-row range. Max 21
        # slots for each binary search plus one slot for the matched row.
        assert all(r["slots_read"]<=1026*22+256 and r["queries"]==1026 and r["peak_rss_kib"]<65536 for r in readings)
        results.append({"rows":count,"payload_bytes":size,"sha256":sha,"build":build,"reads":readings})
        p.unlink()
    p=root/"a";q=root/"b"
    run(["build",p,1000,768]);run(["build",q,1000,768])
    assert digest(p)==digest(q)
report={"platform":platform.platform(),"cpu_count":os.cpu_count(),"loadavg":os.getloadavg(),"binary_sha256":digest(BIN),"warm_cache_possible":True,"results":results,"repeat_build_1000_identical":True}
(OUT/("benchmark-large.json" if os.environ.get("B38_LARGE_ONLY")=="1" else "benchmark.json")).write_text(json.dumps(report,indent=2)+"\n")
