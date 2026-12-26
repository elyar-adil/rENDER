"""Generic exact cache publication-guard diagnostics, no gate changes."""
import argparse
import copy
import json
import re
from pathlib import Path

import svg_cache_loopback_validation as gate


def parse_guards(log):
    lines=log.splitlines()
    prepare=[];stages=[];final=[];publication=[];staged=[]
    for line in lines:
        if line.startswith("stage inline-svg-cache-prepare-guard:"):
            m=re.fullmatch(r"stage inline-svg-cache-prepare-guard: may_stage=(true|false) layout_codes=(\{.*?\}) discovery_codes=(\{.*?\}) store_codes=(\{.*?\})",line)
            assert m,line
            prepare.append({"may_stage":m[1]=="true","layout":json.loads(m[2]),"discovery":json.loads(m[3]),"store":json.loads(m[4])})
        elif line.startswith("stage inline-svg-cache-stage-result:"):
            stages.append(line.split("reason=",1)[1])
        elif line.startswith("stage inline-svg-cache-staged-admission:"):
            m=re.fullmatch(r"stage inline-svg-cache-staged-admission: entries=(\d+) retained_bytes=(\d+) duplicates=(\d+) source_limit=(\d+) entry_limit=(\d+) budget_limit=(\d+)",line)
            assert m,line
            staged.append(list(map(int,m.groups())))
        elif line.startswith("stage inline-svg-cache-final-guard:"):
            m=re.fullmatch(r"stage inline-svg-cache-final-guard: candidate_present=(true|false) candidate_entries=(\d+) candidate_retained_bytes=(\d+) display_codes=(\{.*?\}) raster_codes=(\{.*?\})",line)
            assert m,line
            final.append({"candidate":m[1]=="true","entries":int(m[2]),"bytes":int(m[3]),"display":json.loads(m[4]),"raster":json.loads(m[5])})
        elif line.startswith("stage inline-svg-cache-publication:"):
            publication.append(line.endswith("committed=true"))
        else:
            continue
        assert not any(marker in line for marker in ("NodeId(", "http://", "https://", "file://", "message=", "viewBox=", "style=")), line
    assert len(final)==len(publication) and final
    for value, committed in zip(final,publication):
        assert committed==(value["candidate"] and not value["display"] and not value["raster"]), (value,committed)
        if not value["candidate"]:
            assert value["entries"]==value["bytes"]==0
    return {"prepare":prepare,"stages":stages,"staged":staged,"final":final,"publication":publication}


def core_gate(core_log,deadline_log):
    proof=parse_guards(core_log.read_text())
    p,s,f=proof["prepare"],proof["stages"],proof["final"]
    assert len(p)==len(s)==len(f)==5, proof
    assert s==["Staged","LayoutDiagnostics","Staged","Staged","DiscoveryDiagnostics"],s
    assert proof["publication"]==[True,False,False,False,False]
    assert not p[0]["layout"] and not p[0]["discovery"] and not p[0]["store"]
    assert p[1]["layout"].get("FragmentLimit",0)>0
    assert f[2]["candidate"] and f[2]["entries"]>0 and f[2]["display"].get("ItemLimit",0)>0
    assert f[3]["candidate"] and f[3]["entries"]>0 and f[3]["raster"].get("MissingGlyph",0)>0
    assert not f[3]["display"] and not p[3]["layout"] and not p[3]["discovery"] and not p[3]["store"]
    assert p[4]["discovery"]=={"UnsupportedFilter":1}
    assert len(proof["staged"])==3 and all(row[0]>0 and row[1]>0 for row in proof["staged"])
    clear=re.findall(r"^stage inline-svg-cache-headless-clear: reason=(\w+)$",deadline_log.read_text(),re.M)
    assert clear==["DeadlineBefore","DeadlineAfter","Navigation"],clear
    print("Actual core guard cases: clean staged; layout limit blocked; display ItemLimit and unrelated MissingGlyph block final publication after staging; SVG discovery warning blocked. Deadline/nav clear reasons exact.")
    return {"core":proof,"headless_clear":clear}


def missing_gate(old,new,out):
    out.mkdir()
    html=b"<!doctype html><style>body{margin:0}svg{display:block}</style><svg width='24' height='24'><rect width='24' height='24' fill='#186aa6'/></svg><img width='16' height='16' src='/missing.png'>"
    rows=[]
    with gate.http_origin({"/":(200,"text/html; charset=utf-8",html,{})}) as origin, gate.closed_proxy(origin) as proxy:
        for budget in (0,64):
            arms={}
            for name,binary in (("old",old),("new",new)):
                gate.reset(origin,proxy)
                stem=out/f"{name}-b{budget}"
                health,stderr,wall,rss=gate.run(binary,stem,origin,proxy,budget,1,stage=True)
                assert not proxy.denied and set(origin.requests)=={"/","/missing.png"}
                assert health["images_failed"]==1 and health["images_loaded"]==0
                publications=re.findall(r"^stage inline-svg-cache-publication: committed=(true|false)$",stderr,re.M)
                assert publications
                row={"health":gate.stable_health(health),"raw":gate.rgba(stem.with_suffix(".png")),
                     "publication":publications,"wall_ms":wall,"peak_rss_kib":rss}
                if name=="new":
                    row["guards"]=parse_guards(stderr)
                else:
                    assert "stage inline-svg-cache-final-guard:" not in stderr
                arms[name]=row
            assert arms["old"]["health"]==arms["new"]["health"]
            assert arms["old"]["raw"]==arms["new"]["raw"]
            assert arms["old"]["publication"]==arms["new"]["publication"]
            rows.append({"budget":budget,**arms})
    print("Actual HTTP missing resource: original and diagnostic candidate exact health/raw/publication flags, no inference from missing health counter alone")
    return rows


def normalize_capacity(proof):
    out=copy.deepcopy(proof)
    for item in out.values():
        for row in item["rows"]:
            row.pop("wall_ms")
            row.pop("peak_rss_kib")
            row["health"]["counters"].pop("url")
            row["health"]["counters"].pop("final_url")
    return out


def main():
    p=argparse.ArgumentParser()
    p.add_argument("--core-log",type=Path,required=True)
    p.add_argument("--deadline-log",type=Path,required=True)
    p.add_argument("--old-test-binary",type=Path,required=True)
    p.add_argument("--test-binary",type=Path,required=True)
    p.add_argument("--production-binary",type=Path,required=True)
    p.add_argument("--out",type=Path,required=True)
    a=p.parse_args();out=a.out.resolve();out.mkdir(parents=True,exist_ok=False)
    old,new,prod=a.old_test_binary.resolve(),a.test_binary.resolve(),a.production_binary.resolve()
    assert len({gate.digest(old),gate.digest(new),gate.digest(prod)})==3
    result={"old_sha256":gate.digest(old),"test_sha256":gate.digest(new),"production_sha256":gate.digest(prod),
            "core_guards":core_gate(a.core_log,a.deadline_log)}
    c=out/"canary";c.mkdir();result["canary"]=gate.canary_gate(new,prod,c)
    result["missing"]=missing_gate(old,new,out/"missing")
    oc=out/"old-capacity";oc.mkdir();nc=out/"new-capacity";nc.mkdir()
    result["old_capacity"]=gate.capacity_gate(old,oc)
    result["new_capacity"]=gate.capacity_gate(new,nc)
    assert normalize_capacity(result["old_capacity"])==normalize_capacity(result["new_capacity"])
    (out/"summary.json").write_text(json.dumps(result,indent=2))
    print("Exact old/new closed-loopback actual cap0/64 ABBA: raw/geometry/health/cache counters/publication unchanged; static reason telemetry only")


if __name__=="__main__":
    main()
