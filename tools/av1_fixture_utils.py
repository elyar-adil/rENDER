"""Exact synthetic AV1 WebM source metadata/cluster helpers for native gates."""
import json,subprocess as S

def describe(clip):
 info=json.loads(S.check_output(["ffprobe","-v","error","-show_streams","-show_packets","-of","json",str(clip)],text=True))
 assert len(info["streams"])==1;stream=info["streams"][0];assert stream["codec_type"]=="video" and stream["codec_name"]=="av1" and stream["profile"]=="Main" and stream["pix_fmt"]=="yuv420p" and stream["level"]<=13
 return stream,info["packets"],f"av01.0.{stream['level']:02d}M.08"

def clusters(data):
 def vint(offset,element_id=False):
  first=data[offset];assert first
  width=next(i for i in range(1,9) if first & (0x80>>(i-1)))
  assert not element_id or width<=4
  value=first if element_id else first & ~(0x80>>(width-1))
  for byte in data[offset+1:offset+width]:value=(value<<8)|byte
  return value,width,(not element_id and value==(1<<(7*width))-1)
 def element(offset):
  ident,iw,_=vint(offset,True);n,sw,unknown=vint(offset+iw)
  payload=offset+iw+sw;return ident,payload,None if unknown else payload+n
 ident,payload,end=element(0);assert ident==0x1a45dfa3 and end is not None
 ident,payload,end=element(end);assert ident==0x18538067
 off=payload;found=[]
 while off<len(data):
  ident,payload,end=element(off)
  if ident==0x1f43b675:found.append(off)
  assert end is not None and end<=len(data);off=end
 assert found
 return found
