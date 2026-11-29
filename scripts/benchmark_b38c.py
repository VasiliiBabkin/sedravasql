"""B38c paired experiments on the exact same immutable SEDRROW2 file."""
import hashlib,json,os,platform,statistics,subprocess,tempfile
from pathlib import Path
BASE=Path(os.environ["B38_BASE_BIN"]).resolve()
NEW=Path(os.environ["B38_NEW_BIN"]).resolve()
OUT=Path(os.environ["B38_EVIDENCE"]);OUT.mkdir(parents=True,exist_ok=True)
MODES={"baseline":(BASE,32,False),"seek32":(NEW,32,False),"pread32":(NEW,32,True),"pread256":(NEW,256,True),"pread1024":(NEW,1024,True)}
def digest(p):
    with p.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()
def run(mode,args,profile=False):
    binary,cache,pos=MODES[mode]
    env={**os.environ,"B38_CACHE":str(cache),"B38_POSITIONAL":str(int(pos)),"B38_PROFILE":str(int(profile))}
    code="""import json,resource,subprocess,sys
p=subprocess.run(sys.argv[1:],check=True,capture_output=True,text=True)
print(json.dumps({"output":p.stdout.strip(),"stderr":p.stderr.strip(),"peak_rss_kib":resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss}))"""
    p=subprocess.run(["python3","-c",code,str(binary),*map(str,args)],env=env,check=True,capture_output=True,text=True,timeout=240)
    m=json.loads(p.stdout)
    for x in m["output"].split()[1:]:
        k,v=x.split("=",1);m[k]=float(v) if "." in v else int(v)
    if profile:
        m["profile"]={k:int(v) for k,v in (x.split("=",1) for x in m["stderr"].split()[1:])}
    print(mode,json.dumps(m),flush=True)
    return m
def med(reads):
    return {k:statistics.median(r[k] for r in reads) for k in ("peak_rss_kib","open_ms","point_median_us","point_p95_us","logical_bytes_read","pages_read")}
results=[]
with tempfile.TemporaryDirectory(prefix="b38c-",dir=os.environ["B38_TMP"]) as tmp:
    root=Path(tmp);p=root/"rows"
    # Screening uses 100k. Full-scale validation includes both candidate cache sizes,
    # not just the fastest run; 32-page candidate isolates positional I/O.
    for count,size in [(100_000,768),(1_000_000,768),(1_000_000,1024)]:
        build=run("baseline",["build",p,count,size]);sha=digest(p)
        record={"rows":count,"payload_bytes":size,"build":build,"sha256":sha,"modes":{n:{"reads":[]} for n in MODES}}
        # Screen all five on the first two sizes. Third validates baseline and
        # the two larger cache alternatives.
        modes=list(MODES) if size==768 else ["baseline","pread256","pread1024"]
        record["modes"]={n:{"reads":[]} for n in modes}
        for trial in range(3):
            order=modes if trial%2==0 else list(reversed(modes))
            for n in order:
                r=run(n,["read",p,count,size])
                assert r["queries"]==1026 and r["peak_rss_kib"]<65536 and r["bytes"]==build["bytes"]
                record["modes"][n]["reads"].append(r)
        for n in modes:
            record["modes"][n]["median"]=med(record["modes"][n]["reads"])
        if size==768:
            record["profile"]={n:run(n,["read",p,count,size],True)["profile"] for n in ["seek32","pread32","pread256","pread1024"]}
        assert digest(p)==sha;p.unlink()
        results.append(record)
        (OUT/"paired.json").write_text(json.dumps({"platform":platform.platform(),"cpu_count":os.cpu_count(),"binary_sha256":{"baseline":digest(BASE),"candidate":digest(NEW)},"warm_cache_possible":True,"results":results},indent=2)+"\n")
    for n in ("baseline","pread256"):
        run(n,["build",root/n,1000,768])
    assert digest(root/"baseline")==digest(root/"pread256")
for r in results:
    print("SUMMARY",r["rows"],r["payload_bytes"],json.dumps({n:v["median"] for n,v in r["modes"].items()}),flush=True)
