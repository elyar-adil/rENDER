# rENDER local fontdue patch

Source: upstream fontdue 0.9.3 package already locked in rENDER; original
registry SHA256: 2e57e16b3fe8ff4364c0661fdaac543fb38b29ea9bc9c2f45612d90adf931d2b.
Original MIT, Apache-2.0 and Zlib licenses plus transitive source notices in
`licenses/` are retained. Byte-identical root-level NOTICE copies ensure the
existing desktop packager carries the nested notices without altering its
packaging logic. The Rust source is vendored from that exact cached
package. The copied upstream docs refer to upstream images not included here.

The feature `lazy-glyphs` is off by default; eager `Font::from_bytes` remains
the original API and behavior. The new method `Font::from_bytes_lazy` parses
metadata and only compiles the same glyph geometry on demand. A bounded 2048
cell cache is shared across clones; glyphs after capacity are generated without
retention. Advance-only query avoids outline compilation entirely. No different
rasterizer, image approximation, font substitution, or removed glyph support.

rENDER opts in only for installed font files <=2 MiB, <12000 glyphs. Downloaded
font faces and existing large-face path continue unchanged. The corpus test
compares the eager/candidate paths (metrics and exact bitmap bytes at fractional
sizes, subpixel, cache cap, concurrent demand) with official Linux platform fonts.
