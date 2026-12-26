"""Public-neutral SVG root viewport fixtures. All shapes created for this test."""
import base64,json,pathlib,sys
d=pathlib.Path(sys.argv[1]);d.mkdir(parents=True,exist_ok=True)
BASE='<rect width="20" height="20" fill="#00a040"/><rect width="5" height="20" fill="#d02020"/><rect width="20" height="5" fill="#2040d0"/>'
OUTSIDE='<rect x="-10" width="10" height="20" fill="#d09020"/>'+BASE
ORIGIN='<rect x="5" y="7" width="20" height="20" fill="#00a040"/><rect x="5" y="7" width="5" height="20" fill="#d02020"/><rect x="5" y="7" width="20" height="5" fill="#2040d0"/>'
rows=[
 ("img_default","img",80,40,80,40,"0 0 20 20",None,BASE,""),
 ("img_none","img",80,40,80,40,"0 0 20 20","none",BASE,""),
 ("img_slice","img",80,40,80,40,"0 0 20 20","xMidYMid slice",BASE,""),
 ("img_align","img",80,40,80,40,"0 0 20 20","xMaxYMin meet",BASE,""),
 ("img_outside","img",80,40,80,40,"0 0 20 20",None,OUTSIDE,""),
 ("img_origin","img",80,40,80,40,"5 7 20 20",None,ORIGIN,""),
 ("img_invalid","img",80,40,80,40,"0 0 20 20","invalid",BASE,""),
 ("img_no_viewbox","img",80,40,80,40,None,None,'<rect width="20" height="20" fill="#00a040"/>',""),
 ("inline_default","inline",80,40,80,40,"0 0 20 20",None,BASE,""),
 ("inline_none","inline",80,40,80,40,"0 0 20 20","none",BASE,""),
 ("inline_slice","inline",80,40,80,40,"0 0 20 20","xMidYMid slice",BASE,""),
 ("inline_outside","inline",80,40,80,40,"0 0 20 20",None,OUTSIDE,""),
 ("inline_portrait_align","inline",40,80,40,80,"0 0 20 20","xMinYMax meet",BASE,""),
 ("inline_css_override","inline",40,40,80,40,"0 0 20 20",None,BASE,""),
 ("img_contain","img",80,40,80,80,"0 0 20 20",None,BASE,"object-fit:contain;"),
 ("img_cover","img",80,40,80,80,"0 0 20 20",None,BASE,"object-fit:cover;"),
 ("inline_css_shrink","inline",80,40,40,40,"0 0 20 20",None,BASE,""),
 ("img_css_override","img",40,40,80,40,"0 0 20 20",None,BASE,""),
 ("inline_use_control","inline",80,40,80,40,"0 0 80 40",None,'<defs><symbol id="nested" viewBox="0 0 20 20">'+BASE+'</symbol></defs><use href="#nested" width="80" height="40"/>',""),
 ("inline_equal_aspect","inline",80,40,80,40,"0 0 40 20",None,BASE,""),
 ("inline_origin","inline",80,40,80,40,"5 7 20 20",None,ORIGIN,""),
 ("inline_deferred_origin","inline",320,160,80,40,"1 1 40 20",None,'<path d="M1 1H41V21H1Z" fill="#00a040"/>',""),

]
html=['<!doctype html><meta charset="utf-8"><style>html,body{margin:0;padding:0;background:#fff;} img,svg{display:block;position:absolute;margin:0;padding:0;border:0;}</style>']
manifest=[]
for i,(id,kind,aw,ah,w,h,vb,par,body,extra) in enumerate(rows):
 x=8+(i%4)*100;y=8+(i//4)*100
 style=f'left:{x}px;top:{y}px;width:{w}px;height:{h}px;{extra}'
 attrs=f'width="{aw}" height="{ah}"' +(f' viewBox="{vb}"' if vb is not None else '')+(f' preserveAspectRatio="{par}"' if par is not None else '')
 svg=f'<svg xmlns="http://www.w3.org/2000/svg" {attrs}>{body}</svg>'
 if kind=="img":
  enc=base64.b64encode(svg.encode()).decode()
  html.append(f'<img id="{id}" style="{style}" src="data:image/svg+xml;base64,{enc}">')
 elif id=="inline_deferred_origin":
  html.append(f'<style>#{id}{{{style}}}</style><svg id="{id}" {attrs}>{body}</svg>')
 else:html.append(f'<svg id="{id}" style="{style}" {attrs}>{body}</svg>')
 manifest.append({"id":id,"kind":kind,"x":x,"y":y,"w":w,"h":h,"diagnostic_only":id in ("inline_css_override","inline_css_shrink","img_css_override","img_contain","img_cover")})
(d/"fixture.html").write_text("\n".join(html)+"\n")
(d/"cases.json").write_text(json.dumps(manifest,indent=2)+"\n")
