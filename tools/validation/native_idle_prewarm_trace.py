from pathlib import Path
p=Path("crates/render-browser/src/app.rs")
s=p.read_text();i=s.index("fn commit_compositor_frame");a,b=s[:i],s[i:]
old="        page.frame = surface_to_softbuffer(&frame.surface);"
assert b.count(old)==1
b=b.replace(old,"        let scroll_pack_start = Instant::now();\n"+old+"\n        let scroll_pack_us = scroll_pack_start.elapsed().as_micros();")
old="            );\n        }\n        if active {"
assert b.count(old)>=1
coalesced="active && pending_native_redraw" if "let pending_native_redraw" in b else "false"
b=b.replace(old,'''            );
            eprintln!(
                "NATIVE_SCROLL_STAGE generation={} pixels={} pack_us={} offset={} render_us={} content={} viewport={} coalesced={}",
                identity.generation, page.frame.len(), scroll_pack_us, identity.scroll_offset.y, frame.render_time.as_micros(), frame.content_height, frame.viewport_height, COALESCED_EXPR
            );
        }
        if active {'''.replace("COALESCED_EXPR",coalesced),1)
s=a+b
i=s.index("fn apply_scroll_delta");a,b=s[:i],s[i:]
old="            let shifted = self.shift_page_surface_for_scroll(id, applied);"
assert b.count(old)==1
b=b.replace(old,"            let predictive_shift_start = Instant::now();\n"+old+"\n            let predictive_shift_us = predictive_shift_start.elapsed().as_micros();")
old="            self.repaint_chrome();\n        }\n        changed"
assert b.count(old)==1
b=b.replace(old,'''            let predictive_compose_start = Instant::now();
            self.repaint_chrome();
            if env::var_os("RENDER_DEBUG_FRAME").is_some() {
                eprintln!(
                    "NATIVE_SCROLL_PREDICT shifted={} delta={} shift_us={} compose_us={}",
                    shifted, applied, predictive_shift_us, predictive_compose_start.elapsed().as_micros()
                );
            }
        }
        changed''')
p.write_text(a+b)

p=Path("crates/render-browser/src/compositor.rs")
s=p.read_text()
old="            if prewarm_only {\n                let warmed = compositor.prewarm_one_document_band("
if old in s:
    assert s.count(old)==1
    s=s.replace(old,"""            if prewarm_only {
                if std::env::var_os("RENDER_DEBUG_COMPOSITOR").is_some() {
                    eprintln!("NATIVE_IDLE_PREWARM_BEGIN");
                }
                let warmed = compositor.prewarm_one_document_band(""")
    p.write_text(s)
