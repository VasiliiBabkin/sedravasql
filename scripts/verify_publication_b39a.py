"""Actual SIGKILL at explicit publication barriers; not power-loss simulation."""
import hashlib,json,os,selectors,subprocess,tempfile
from pathlib import Path
BIN=Path(os.environ["B39_BIN"]).resolve()
OUT=Path(os.environ["B39_EVIDENCE"]);OUT.mkdir(parents=True,exist_ok=True)
CUTS=("directory","rows","history","generation_sync","head_sync","rename","published")
def run(root,*args,ok=True):
    p=subprocess.run([str(BIN),args[0],str(root),*args[1:]],capture_output=True,text=True,timeout=30,env={k:v for k,v in os.environ.items() if k!="B39_CUT"})
    assert (p.returncode==0)==ok,(args,p.returncode,p.stdout,p.stderr)
    return json.loads(p.stdout) if p.stdout.strip() else None
def setup(root):
    root.mkdir(mode=0o700);run(root,"init");run(root,"commit","seed")
    return run(root,"inspect")
def snapshot(root):
    return (root/"CURRENT").read_bytes(),run(root,"inspect")
def cut(root,stage):
    p=subprocess.Popen([str(BIN),"commit",str(root),"change"],env={**os.environ,"B39_CUT":stage},stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
    try:
        with selectors.DefaultSelector() as s:
            s.register(p.stdout,selectors.EVENT_READ)
            assert s.select(30),stage
            assert p.stdout.readline().strip()=="CUT "+stage,stage
        # A second cooperating process must not enter while first owns lock.
        run(root,"inspect",ok=False)
        p.kill();p.wait(timeout=5);assert p.returncode==-9
    finally:
        if p.poll() is None:p.kill();p.wait()
def bytes_written(root):
    return sum(p.stat().st_size for p in root.rglob("*") if p.is_file())
result=[]
with tempfile.TemporaryDirectory(prefix="b39a-",dir=os.environ["B39_TMP"]) as temp:
    t=Path(temp)
    good=t/"good";old=setup(good);receipt=run(good,"commit","change");new=run(good,"inspect")
    assert old["sequence"]==1 and new["sequence"]==2 and receipt["sequence"]==2
    assert {(r["namespace"],r["key"]):(r["revision"],r["value"]) for r in new["rows"]}=={("catalog","a"):(2,"changed"),("events","e"):(2,None),("events","f"):(1,"work")}
    assert len(new["receipts"])==2
    for stage in CUTS:
        for trial in range(5):
            root=t/f"{stage}-{trial}";setup(root);before=(root/"CURRENT").read_bytes()
            cut(root,stage)
            expected=new if stage in ("rename","published") else old
            observed=run(root,"inspect");assert observed==expected,(stage,observed)
            if expected==old:assert (root/"CURRENT").read_bytes()==before
            reply=run(root,"commit","change")
            assert reply=={**receipt,"replayed":expected==new},(stage,reply)
            assert run(root,"inspect")==new
            current=(root/"CURRENT").read_bytes();physical=bytes_written(root)
            assert run(root,"commit","change")=={**receipt,"replayed":True}
            assert run(root,"inspect")==new and (root/"CURRENT").read_bytes()==current and bytes_written(root)==physical
            for name in ("different","stale"):run(root,"commit",name,ok=False)
            assert (root/"CURRENT").read_bytes()==current and bytes_written(root)==physical
            result.append({"stage":stage,"trial":trial,"observed_sequence":observed["sequence"],"retry_replayed":reply["replayed"],"lock_denied":True,"same_state_and_receipt":True})
    # Corruption and no silent fallback to older committed generation.
    for part in ("CURRENT","rows","history"):
        root=t/f"corrupt-{part}";setup(root);run(root,"commit","change")
        h=json.loads((root/"CURRENT").read_bytes().split(b"\n",1)[1]);p=root/part if part=="CURRENT" else root/h["dir"]/part
        data=bytearray(p.read_bytes());data[-1]^=1;p.write_bytes(data)
        run(root,"inspect",ok=False);run(root,"commit","change",ok=False);run(root,"init",ok=False)
    # Valid SHA for both files and CURRENT is insufficient if row image and
    # receipts belong to different generations. Recompute hashes deliberately.
    root=t/"mixed-generation";setup(root)
    old_head=json.loads((root/"CURRENT").read_bytes().split(b"\n",1)[1])
    run(root,"commit","change")
    head=json.loads((root/"CURRENT").read_bytes().split(b"\n",1)[1])
    path=root/head["dir"]/"rows";path.write_bytes((root/old_head["dir"]/"rows").read_bytes())
    head["rows_sha256"]=hashlib.sha256(path.read_bytes()).hexdigest()
    b=json.dumps(head,separators=(",",":"),ensure_ascii=False).encode()
    (root/"CURRENT").write_bytes(hashlib.sha256(b).hexdigest().encode()+b"\n"+b)
    run(root,"inspect",ok=False);run(root,"commit","change",ok=False)
    root=t/"missing-current";setup(root);(root/"CURRENT").unlink()
    run(root,"inspect",ok=False);run(root,"init",ok=False)
    # Actual retained disk cost (not physical writes/SSD amplification).
    root=t/"volume";root.mkdir(mode=0o700);run(root,"init");size0=bytes_written(root);run(root,"commit","seed");size1=bytes_written(root);run(root,"commit","change");size2=bytes_written(root)
    report={"cuts":list(CUTS),"trials":result,"actual_sigkill_cases":len(result),"corruption_refusals":3,"mixed_generation_rehashed_refused":True,"missing_head_refused":True,"retained_file_bytes":[size0,size1,size2],"binary_sha256":hashlib.sha256(BIN.read_bytes()).hexdigest(),"scope":"process death; no physical power-loss or filesystem-fault simulation"}
(OUT/"faults.json").write_text(json.dumps(report,indent=2)+"\n")
print("PASS",len(result),"actual SIGKILL cases; 7 barriers; concurrent lock refusal; exact retry; 3 corruption refusals; rehashed mixed generation refusal; missing head refusal; retained bytes",report["retained_file_bytes"])
