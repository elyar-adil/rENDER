"""Neutral inline-SVG scope gate and pinned named WPT baseline comparison."""
import argparse
from pathlib import Path
import importlib.util
import json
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
# Separate nonvacuity control, not included in the 13 sizing target outcomes.
CONTROLS=["svg/painting/reftests/large-transform-001.html"]
MATCH_D2={
    "fixed_block","fixed_inline_block","default_display","percent_width_auto_height",
    "auto_width_fixed_height","em_width_auto_height","auto_width_em_height","absolute_attrs",
    "zero_width","padding_border_box","flex_item","grid_item","display_none","display_contents",
    "aspect_mismatch","fractional_alignment","nested_viewport",
}
def manifest(root, output, control_output):
    helper=Path(__file__).parent/"wpt/discover-reftests.py"
    spec=importlib.util.spec_from_file_location("wpt_discover",helper)
    mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
    def write_pairs(cases, destination, count):
        pairs=[]
        for path in cases:
            parser=mod.ReferenceLinks()
            parser.feed((root/path).read_text())
            assert len(parser.matches)==1 and not parser.mismatches, path
            pairs.append((path, mod.resolve_reference(root,path,parser.matches[0])))
        assert len(pairs)==len(set(pairs))==count
        destination.write_text("".join("\t".join(pair)+"\n" for pair in pairs))
    write_pairs(CASES,output,13)
    write_pairs(CONTROLS,control_output,1)
    print("exact named WPT static SVG sizing targets",len(CASES),"separate positive controls",len(CONTROLS))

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
    m=subs.add_parser("manifest");m.add_argument("root",type=Path);m.add_argument("output",type=Path);m.add_argument("control_output",type=Path)
    n=subs.add_parser("neutral");n.add_argument("path",type=Path)
    a=p.parse_args()
    if a.action=="manifest":manifest(a.root.resolve(),a.output,a.control_output)
    else:neutral(a.path)
if __name__=="__main__":main()
