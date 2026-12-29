from pathlib import Path
import sys
variant=sys.argv[1]
p=Path("crates/render-browser/src/app.rs")
s=p.read_text()
start=s.index("fn commit_compositor_frame")
a=s[:start];b=s[start:]
line="        page.frame = surface_to_softbuffer(&frame.surface);" if variant=="base" else "        surface_to_softbuffer_into(&frame.surface, &mut page.frame);"
assert b.count(line)==1
b=b.replace(line,"        let old_pack_ptr = page.frame.as_ptr();\n        let old_pack_capacity = page.frame.capacity();\n        let scroll_pack_start = Instant::now();\n"+line+"\n        let scroll_pack_us = scroll_pack_start.elapsed().as_micros();\n        let scroll_pack_reused = old_pack_ptr == page.frame.as_ptr() && old_pack_capacity == page.frame.capacity();")
mark="            );\n        }\n        if active {"
assert b.count(mark)>=1
b=b.replace(mark,'''            );
            eprintln!(
                "NATIVE_SCROLL_STAGE generation={} pixels={} pack_us={} offset={} reused={}",
                identity.generation, page.frame.len(), scroll_pack_us, identity.scroll_offset.y, scroll_pack_reused
            );
        }
        if active {''',1)
p.write_text(a+b)
p=Path("crates/render-browser/src/platform_presenter.rs")
s=p.read_text()
line="        let page_pixels = surface_to_softbuffer(page);" if variant=="base" else "        let packed = surface_to_softbuffer(page);"
variable="page_pixels" if variant=="base" else "packed"
assert s.count(line)==1
s=s.replace(line,"        let pack_started = Instant::now();\n"+line+f'''\n        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {{
            eprintln!("NATIVE_SCROLL_SOFTBUFFER_PACK pixels={{}} pack_us={{}}", {variable}.len(), pack_started.elapsed().as_micros());
        }}''')
if variant=="new":
    i=s.index("    fn present_page_with_packed(")
    a=s[:i];b=s[i:]
    line="        let started = Instant::now();"
    assert b.count(line)==1
    b=b.replace(line,line+'''\n        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!("NATIVE_SCROLL_SOFTBUFFER_REUSE pixels={}", packed.len());
        }''')
    s=a+b
p.write_text(s)
p=Path("crates/render-browser/src/gpu_presenter.rs")
s=p.read_text()
old="        let (copy_width, copy_height) = write_page_rgba("
assert s.count(old)==1
s=s.replace(old,"        let pack_started = Instant::now();\n"+old)
old="        // "+chr(96)+"base"+chr(96)+" is only the source for a later full-window upload;"
assert s.count(old)==1
s=s.replace(old,'''        if std::env::var_os("RENDER_DEBUG_FRAME").is_some() {
            eprintln!("NATIVE_SCROLL_GPU_PACK pixels={} pack_us={}", u64::from(copy_width) * u64::from(copy_height), pack_started.elapsed().as_micros());
        }
'''+old)
p.write_text(s)
