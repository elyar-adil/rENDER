use render_core::document::{Document, DocumentBackends, DocumentRenderOptions};
use render_core::image::{DecodedImage, ImageLimits, ImageResources};
use render_core::layout::{LayoutOptions, PhysicalRect, PhysicalSize, SimpleTextMeasurer};
use render_core::paint::{Color, DisplayCommand, NoGlyphMasks, ReferenceTextShaper};
use url::Url;

#[test]
fn decoded_frame_contained_in_flex_video_box_with_overflowing_descendant() {
    let document = Document::parse(
        "<!doctype html><style>         html,body{margin:0;background:white}         #outer{margin:40px;width:320px;height:220px;display:flex;flex-direction:column;background:black}         #region{flex:1 1 0%;overflow:hidden}         #frame,video{width:100%;height:100%}         video{object-fit:contain}         #large{height:500px;width:10px;background:blue}         </style><div id=outer><div id=region><div id=frame><video id=movie></video></div><div id=large></div></div></div>",
    );
    let node = |id| {
        document
            .dom()
            .nodes()
            .find(|(node, _)| document.dom().attribute(*node, "id").ok().flatten() == Some(id))
            .expect("fixture element")
            .0
    };
    let player = node("movie");
    let mut images = ImageResources::default();
    let green = Color::rgb(13, 200, 60);
    images
        .set_video_frame(
            player,
            &Url::parse("https://example.test/video.mp4").unwrap(),
            DecodedImage::from_pixels(160, 90, vec![green; 160 * 90]).unwrap(),
            ImageLimits::default(),
        )
        .unwrap();
    let render = document.render_with_images(
        DocumentRenderOptions {
            layout: LayoutOptions {
                viewport: PhysicalSize {
                    width: 640.0,
                    height: 360.0,
                },
                ..LayoutOptions::default()
            },
            ..DocumentRenderOptions::default()
        },
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    for id in ["outer", "region", "frame", "movie"] {
        let geometry = render
            .layout
            .fragments
            .reachable_fragments()
            .find(|fragment| fragment.source == Some(node(id)))
            .unwrap()
            .rect;
        assert_eq!(
            geometry,
            PhysicalRect::new(40.0, 40.0, 320.0, 220.0),
            "{id}"
        );
    }
    let frames: Vec<_> = render
        .display
        .list
        .items()
        .iter()
        .filter(|item| {
            item.source == Some(player) && matches!(item.command, DisplayCommand::Image(_))
        })
        .collect();
    assert_eq!(frames.len(), 1, "exactly one presented frame");
    assert_eq!(
        frames[0].bounds,
        PhysicalRect::new(40.0, 60.0, 320.0, 180.0)
    );
    let surface = &render.raster.surface;
    assert_eq!(surface.pixel(50, 59), Some(Color::rgb(0, 0, 0)));
    assert_eq!(surface.pixel(50, 60), Some(green));
    assert_eq!(surface.pixel(359, 239), Some(green));
    assert_eq!(surface.pixel(50, 240), Some(Color::rgb(0, 0, 0)));
    assert_eq!(surface.pixel(45, 261), Some(Color::rgb(255, 255, 255)));
}
