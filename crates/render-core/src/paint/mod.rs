//! Display-list construction, incremental diffing, and CPU reference painting.

mod checkbox;
mod color;
mod compositor;
pub(crate) mod coverage;
pub use coverage::polygon_coverage;
mod display_list;
mod raster;
mod scene;
pub(crate) mod sticky;
pub(crate) mod viewport_projection;

pub use color::{Color, SystemPalette};
pub use compositor::{CompositorCache, CompositorStats, DEFAULT_COMPOSITOR_BAND_HEIGHT};
pub use display_list::{
    BlendMode, BorderPaint, BoxShadowPaint, ClipFillRule, ClipPathResolver, ClipShape,
    CompositingReason, ConicGradient, DisplayCommand, DisplayItem, DisplayItemId, DisplayList,
    DisplayListBuildOutput, DisplayListBuilderLimits, DisplayListBuilderOptions,
    DisplayListDiagnostic, DisplayListDiagnosticCode, DisplayListDiff, FontInstanceId, GlyphId,
    GlyphInstance, GlyphRun, GradientStop, ImagePaint, ImageResourceId, LinearGradient,
    ListMarkerPaint, ListMarkerShape, PaintCoordinateSpace, PaintPhase, RadialGradient,
    ReferenceTextShaper, StackingContext, TextDecoration, TextDecorationLine, TextDecorationStyle,
    TextShadowPaint, TextShaper, Transform2D, build_display_list, build_display_list_with_images,
    build_display_list_with_images_and_clip_paths,
    build_display_list_with_images_clip_paths_and_containers,
    build_display_list_with_nested_scroll,
};
pub use raster::{
    CpuRasterOutput, CpuRasterizer, GlyphMask, GlyphMaskProvider, NoGlyphMasks,
    NoRasterCancellation, RasterCancelled, RasterControl, RasterDiagnostic, RasterDiagnosticCode,
    RasterRequest, Surface, composite_surface, prune_unused_scaled_images,
};
pub use scene::{
    DEFAULT_PAINT_TILE_SIZE, PaintChunk, PaintChunkClassification, PaintDamage,
    PaintFallbackReason, PaintScene, PaintSceneClassification, PaintTile, RetainedFrame,
};

mod scoped_hit;
pub use scoped_hit::hit_test_scoped_display_list;
