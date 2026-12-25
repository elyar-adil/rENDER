"""Compare exact old/new actual neutral geometry and independent Chromium.
Report original 24 separately from seven additional scope controls.
"""
from pathlib import Path
import argparse
import json
from PIL import Image

POSITIVE={"auto_both_attrs","auto_both_attrs_px","auto_both_attrs_upper_px"}
EXTRA={"auto_both_attrs_px","auto_both_attrs_upper_px","attrs_fixed_css_override","attrs_one_auto","attrs_percentage_css","attrs_percentage_auto","attrs_fractional_auto"}

def same_rect(a,b):
    if a is None or b is None:return a is b
    return all(abs(x-y)<0.05 for x,y in zip(a,b))

def gate(base, candidate):
    old=json.loads((base/"comparison.json").read_text())
    new=json.loads((candidate/"comparison.json").read_text())
    assert not old["reference_dpr_changes"] and not new["reference_dpr_changes"]
    assert set(new["actual_dpr_changes"])==set(old["actual_dpr_changes"])-POSITIVE
    for d in (1,2):
        oldrows=old[str(d)]["cases"];newrows=new[str(d)]["cases"]
        assert len(oldrows)==len(newrows)==31
        assert [x["case"] for x in oldrows]==[x["case"] for x in newrows]
        assert old[str(d)]["nested_inner"]==new[str(d)]["nested_inner"]
        with Image.open(base/f"d{d}/actual.png") as ai, Image.open(candidate/f"d{d}/actual.png") as bi, Image.open(candidate/f"d{d}/chromium.png") as ci:
            a=ai.convert("RGBA");b=bi.convert("RGBA");c=ci.convert("RGBA")
            for i,(x,y) in enumerate(zip(oldrows,newrows)):
                name=x["case"]
                assert same_rect(x["reference"],y["reference"]), (name,x["reference"],y["reference"])
                assert x["parent_same"] and y["parent_same"]
                left=12+(i%4)*185;top=12+(i//4)*154
                crop=(left*d,top*d,(left+160)*d,(top+118)*d)
                if name in POSITIVE:
                    assert y["same"] and y["actual"][2:]==[36,24], (name,d,y)
                    assert x["actual"][2:]==([36,24] if d==1 else [72,48]), (name,d,x)
                    for dx,dy in [(8,8),(44,8)]:
                        pos=((left+dx)*d,(top+dy)*d)
                        assert b.getpixel(pos)==c.getpixel(pos), (name,d,pos)
                    if d==1:assert a.crop(crop).tobytes()==b.crop(crop).tobytes(), (name,d)
                else:
                    assert same_rect(x["actual"],y["actual"]), (name,d,x,y)
                    assert x["same"]==y["same"]
                    assert a.crop(crop).tobytes()==b.crop(crop).tobytes(), (name,d,"changed non-target pixels")
            a.close();b.close();c.close()
        # The old independent suite remains the original 24, not a wider score.
        original=[(x,y) for x,y in zip(oldrows,newrows) if x["case"] not in EXTRA]
        extra=[(x,y) for x,y in zip(oldrows,newrows) if x["case"] in EXTRA]
        assert len(original)==24 and len(extra)==7
        assert sum(y["same"] for x,y in original)==19
        print("B neutral original24 DPR",d,"base",sum(x["same"] for x,y in original),"candidate",sum(y["same"] for x,y in original))
        print("B neutral extra7 DPR",d,"base",sum(x["same"] for x,y in extra),"candidate",sum(y["same"] for x,y in extra))
    print("B scope gate: 3 integral auto cases exact DPR1/2, every other case rect and cropped RGBA unchanged")

if __name__=="__main__":
    p=argparse.ArgumentParser();p.add_argument("base",type=Path);p.add_argument("candidate",type=Path)
    a=p.parse_args();gate(a.base,a.candidate)
