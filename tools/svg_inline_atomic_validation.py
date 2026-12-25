"""Neutral inline-SVG scope gate and pinned named WPT baseline comparison."""
import argparse
from pathlib import Path
import importlib.util
import json
from collections import Counter
PIN="c7fdee80f3f17b4e9813964916afdfd57ace863f"
# Every entry was inspected at the official pin and has rel=match. The
# testharness-based siblings are not static reftests and are not counted.
CASES=[
    "css/css-sizing/svg-intrinsic-size-005.html",
    "css/css-sizing/svg-intrinsic-size-006.html",
    "css/css-sizing/svg-intrinsic-size-007.tentative.html",
    "svg/coordinate-systems/outer-svg-intrinsic-size-003.html",
    "svg/coordinate-systems/outer-svg-intrinsic-size-004.html",
    "svg/coordinate-systems/outer-svg-intrinsic-size-005.html",
    "svg/layout/svg-embed-intrinsic-size-min-size.html",
    "svg/layout/svg-intrinsic-size-min-size.html",
    "css/css-display/display-contents-svg-elements.html",
    "css/css-inline/baseline-shift/baseline-shift-bottom-svg.html",
    "css/css-inline/baseline-shift/baseline-shift-center-svg.html",
    "css/css-inline/baseline-shift/baseline-shift-length-percentage-svg.html",
    "css/css-inline/baseline-shift/baseline-shift-top-svg.html",
]
MATCH_D2={
    "fixed_block","fixed_inline_block","default_display","percent_width_auto_height",
    "auto_width_fixed_height","em_width_auto_height","auto_width_em_height","absolute_attrs",
    "zero_width","padding_border_box","flex_item","grid_item","display_none","display_contents",
    "aspect_mismatch","fractional_alignment","nested_viewport",
}
def manifest(root, output):
    helper=Path(__file__).parent/"wpt/discover-reftests.py"
    spec=importlib.util.spec_from_file_location("wpt_discover",helper)
    mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
    pairs=[]
    for path in CASES:
        parser=mod.ReferenceLinks()
        parser.feed((root/path).read_text())
        assert len(parser.matches)==1 and not parser.mismatches, path
        pairs.append((path, mod.resolve_reference(root,path,parser.matches[0])))
    assert len(pairs)==len(set(pairs))==13
    output.write_text("".join("\t".join(pair)+"\n" for pair in pairs))
    print("exact named WPT static SVG pairs",len(pairs))

def baseline(manifest, log, status, output):
    expected={tuple(line.split("\t")) for line in manifest.read_text().splitlines()}
    outcomes={}
    summaries=[]
    for line in log.read_text().splitlines():
        if line.startswith("WPT_RESULT\t"):
            _,outcome,test,reference,_=line.split("\t",4)
            assert outcome in {"pass","fail","unsupported","skip"}, line
            pair=(test,reference)
            assert pair not in outcomes
            outcomes[pair]=outcome
        if line.startswith("WPT_SUMMARY\t"):
            summaries.append(dict(x.split("=",1) for x in line.split("\t")[1:]))
    assert len(summaries)==1 and set(outcomes)==expected and len(expected)==13
    summary=summaries[0];counts=Counter(outcomes.values())
    assert summary["profile"]=="system-fonts" and int(summary["cases"])==len(expected)
    assert summary["infrastructure"]==summary["crash"]=="0"
    for k in ["pass","fail","unsupported","skip"]:assert int(summary[k])==counts[k]
    assert counts["pass"]>0
    assert status==(101 if counts["fail"] else 0), (status,counts)
    output.write_text(f"# revision {PIN}\n# profile system-fonts\n"+"".join(f"{outcome}\t{t}\t{r}\n" for (t,r),outcome in sorted(outcomes.items())))
    print("measured base named WPT",dict(counts))

def neutral(path):
    result=json.loads(path.read_text())
    for scale in ("1","2"):
        rows={x["case"]:x for x in result[scale]["cases"]}
        assert len(rows)==24
        assert all(row["parent_same"] for row in rows.values())
        prior=MATCH_D2|({"auto_both_attrs"} if scale=="1" else set())
        assert all(rows[name]["same"] for name in prior), [name for name in prior if not rows[name]["same"]]
        assert rows["fixed_inline"]["same"] and rows["fixed_inline"]["actual"][2:]==[32,24]
        # A restores the principal box; the ratio-only sizing correction is
        # independent and not credited unless future work changes its used size.
        restored=rows["ratio_only_inline"]["actual"]
        assert restored is not None and restored[2]>0 and restored[3]>0
        assert rows["nested_viewport"]["same"]
        assert result[scale]["nested_inner"]["actual"]==[567,782,24,18]
        assert rows["transform_guard"]["actual"]==[382,782,32,24]
    assert result["reference_dpr_changes"]==[]
    assert result["actual_dpr_changes"]==["auto_both_attrs"]
    print("neutral A geometry: fixed inline now matches Chromium D1/D2; prior controls retained; ratio-only box restored; C and B still distinct")

def main():
    p=argparse.ArgumentParser();subs=p.add_subparsers(dest="action",required=True)
    m=subs.add_parser("manifest");m.add_argument("root",type=Path);m.add_argument("output",type=Path)
    b=subs.add_parser("baseline");b.add_argument("manifest",type=Path);b.add_argument("log",type=Path);b.add_argument("status",type=int);b.add_argument("output",type=Path)
    n=subs.add_parser("neutral");n.add_argument("path",type=Path)
    a=p.parse_args()
    if a.action=="manifest":manifest(a.root.resolve(),a.output)
    elif a.action=="baseline":baseline(a.manifest,a.log,a.status,a.output)
    else:neutral(a.path)
if __name__=="__main__":main()
