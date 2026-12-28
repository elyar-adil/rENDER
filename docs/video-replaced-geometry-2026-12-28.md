# Decoded video content-edge geometry: neutral browser reproduction

This is not a site-specific fix or a claim that any particular live video site is now corrected. All media in these tests is an originally authored silent green AVC clip. It can be recreated with:

```sh
ffmpeg -f lavfi -i 'color=c=0x20e020:s=160x90:r=5' -t 2 -c:v libx264 -profile:v baseline -pix_fmt yuv420p -movflags +faststart -an green.mp4
```

The exact baseline was `b7f97532397b0ecfc3410d356344d444e28016de`. Chromium 158.0.8127.0 and the actual rENDER headless browser both decoded the clip to 160×90 pixels. Ordinary rectangular, positioned/overflow-hidden container, nested wrapper, grid, flex, aspect-ratio padding wrapper, root-scroll and dynamic video re-layout controls were explored. The initial suspected positioned-root deferral leak was **not** reproduced: the rectangular positioned clip and transformed clip were painted correctly. The valid static-overflow escape case was instead over-clipped; that separate positioning gap is not changed here.

Confirmed visible defects and corrections:

- A video with its own `border-radius` painted square pixels through the rounded content edge. A 160×90, 25px radius video produced 14,400 green pixels in baseline versus 13,833 Chromium at DPR1; at DPR2 baseline 57,600 versus Chromium 55,409. Correct replaced-content clipping uses the content edge, inset by both border and padding from the outer radius, including `object-fit:cover`. The no-radius exact-fill path still avoids a redundant clip.
- The UA default for video incorrectly used the CSS initial `object-fit:fill`. A 160×160 box stretched all 25,600 pixels instead of letterboxing the 160×90 frame (Chrome 14,400). Video now uses UA `contain`, while author `fill` and image initial `fill` remain unchanged.
- The object position was always centered regardless of CSS. The CSS Images one-, two- and four-component grammar is now parsed into normalized length/percentage axes and resolved against signed free space, including negative free space for `none`/`cover`. Invalid three-component values and same-axis keyword pairs are rejected. Author object-position does not change the laid-out box; the object is clipped to its content edge.

Candidate actual headless vs Chromium: 33 authored AVC case×DPR controls (DPR 1, 1.5, 2), 21 complete green masks match exactly; across all 33, zero pixels missing from the Chromium green-mask interior after a one-physical-pixel erosion, and zero green pixels outside the one-pixel dilation of the Chromium mask. Remaining differences are antialias boundaries, including the fractional-DPR centered letterbox edge. Rounded clipping uses the existing circular-corner raster representation; exact elliptical/asymmetric radii and CSSOM transformed rect projection are not newly implemented. This work does not claim full native video playback speed or hardware acceleration.

## Native retained resources

The initial native `PageRenderWorker` full frame placed the rounded AVC frame correctly at DPR1.5 (bounds `[90,285,330,420)`, green count 31,164). A 100 CSS-pixel root scroll through the dedicated compositor then made the entire video disappear (green count zero). This was not a geometry-test coordinate error: the full job overlaid live canvas/video on the network image table, but both retained replay paths looked up display-list image IDs in the network-only table. IDs are local to that table, so a late network image could even resolve to the wrong bitmap.

Full render now returns the exact accepted resource-ID table with its paint scene. A native opt-in transfers any augmented table generated during document painting (inline SVG or iframe), without retaining an extra table in one-shot rendering. The native page replaces that snapshot on full scene acceptance and clears it on new document or zoom invalidation; both integer-band/fractional compositor and retained CPU replay use it. Decoded pixels are Arc-backed; retaining accepted content until scene replacement is intentional, and no new video throughput/memory claim is made.

Native decoded-AVC regression: initial/100 CSS scroll green counts 31,164, with a deliberate colliding live network poster ID; 101 CSS fractional scroll 30,992, matching the actual independent rENDER headless full-frame result and a fresh native full render **pixel-for-pixel**. Chromium fractional reference 31,139 green: zero missing eroded-interior pixels and zero excess beyond 1 physical px dilation (the difference is a one-row antialias boundary). Retained CPU fallback at 100 CSS restored 31,164. The earlier zero-frame failure remains the negative control. This is a generic reproduced native replay defect, not a claim that the live Bilibili issue was reproduced.
