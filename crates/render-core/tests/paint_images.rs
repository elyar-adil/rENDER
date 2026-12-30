use render_core::document::{Document, DocumentBackends, DocumentRenderOptions};
use render_core::image::{DecodedImage, ImageLimits, ImageResources, discover_images_with_styles};
use render_core::layout::SimpleTextMeasurer;
use render_core::paint::{Color, NoGlyphMasks, ReferenceTextShaper};
use url::Url;

fn target_id(document: &Document, id: &str) -> render_core::dom::NodeId {
    let mut pending = vec![document.dom().document()];
    while let Some(node) = pending.pop() {
        if document.dom().attribute(node, "id").ok().flatten() == Some(id) {
            return node;
        }
        pending.extend(
            document
                .dom()
                .children(node)
                .unwrap_or_default()
                .iter()
                .rev(),
        );
    }
    panic!("missing test element #{id}");
}

#[test]
fn explicit_background_size_scales_the_bitmap_inside_the_padding_box() {
    // The common shortcut-link pattern: a 96x96 brand PNG on an 18px high
    // inline-block with `background-size:18px 18px` and the common
    // `background-position-y` longhand. Before background-size was consumed,
    // the bitmap painted at its intrinsic 96x96 size, so only the top-left
    // corner of each logo filled the tile (red JD, black QQ/12306 blocks).
    let document = Document::parse(
        "<!doctype html><style>\
         html, body { display:block; margin:0; background:#fff }\
         .icon-site { display:inline-block; height:18px; padding-left:25px;\
                      overflow:hidden; white-space:nowrap; font-size:12px;\
                      background-image:url(jd.png);\
                      background-size:18px 18px; background-repeat:no-repeat;\
                      background-position-y:2px }\
         </style>\
         <a id='tile' class='icon-site' href='#'>京东热卖</a>",
    );
    let url = Url::parse("https://example.test/page.html").unwrap();
    let initial = document.render_reference(DocumentRenderOptions::default());
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &url,
        ImageLimits::default(),
    );
    let key = discovery
        .resources
        .iter()
        .find(|resource| resource.key.requested_url.as_str().ends_with("jd.png"))
        .expect("inline background image should be discovered")
        .key
        .clone();
    let image = DecodedImage::from_pixels(96, 96, vec![Color::rgb(255, 0, 0); 96 * 96]).unwrap();
    let mut images = ImageResources::default();
    images.insert(key, image, ImageLimits::default()).unwrap();

    let render = document.render_with_images(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    let tile = target_id(&document, "tile");
    let item = render
        .display
        .list
        .items()
        .iter()
        .find(|item| {
            item.source == Some(tile)
                && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
        })
        .expect("background image should paint");
    #[allow(
        clippy::float_cmp,
        reason = "the geometry is derived from exact integral pixel values"
    )]
    {
        assert_eq!(item.bounds.origin.x, 0.0);
        assert_eq!(item.bounds.origin.y, 2.0);
        assert_eq!(item.bounds.size.width, 18.0);
        assert_eq!(item.bounds.size.height, 18.0);
    }

    // The image starts at y=2, so the anchor's first row stays white; the
    // bitmap is 18px wide and does not spill into the text at 19px.
    assert_eq!(
        render.raster.surface.pixel(0, 0),
        Some(Color::rgb(255, 255, 255))
    );
    assert_eq!(
        render.raster.surface.pixel(1, 3),
        Some(Color::rgb(255, 0, 0))
    );
    assert_eq!(
        render.raster.surface.pixel(19, 3),
        Some(Color::rgb(255, 255, 255))
    );
}

#[test]
fn explicit_background_size_scales_a_96px_source_into_a_32px_tile() {
    // A 32px square tile (e.g. a shortcut icon at 2x density) must scale the
    // 96x96 source to 32x32. The old painter used the intrinsic 96x96 size,
    // leaving only the source's top-left corner visible as a coloured/black
    // rectangle.
    let document = Document::parse(
        "<!doctype html><style>\
         html, body { display:block; margin:0; background:#fff }\
         #tile32 { position:absolute; left:100px; top:10px; width:32px; height:32px;\
                   background-image:url(jd.png); background-size:32px 32px;\
                   background-position:center; background-repeat:no-repeat }\
         </style><div id='tile32'></div>",
    );
    let url = Url::parse("https://example.test/page.html").unwrap();
    let initial = document.render_reference(DocumentRenderOptions::default());
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &url,
        ImageLimits::default(),
    );
    let key = discovery
        .resources
        .first()
        .expect("background image should be discovered")
        .key
        .clone();
    let image = DecodedImage::from_pixels(96, 96, vec![Color::rgb(255, 0, 0); 96 * 96]).unwrap();
    let mut images = ImageResources::default();
    images.insert(key, image, ImageLimits::default()).unwrap();

    let render = document.render_with_images(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    let tile = target_id(&document, "tile32");
    let item = render
        .display
        .list
        .items()
        .iter()
        .find(|item| {
            item.source == Some(tile)
                && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
        })
        .expect("background image should paint");
    #[allow(
        clippy::float_cmp,
        reason = "the geometry is derived from exact integral pixel values"
    )]
    {
        assert_eq!(item.bounds.origin.x, 100.0);
        assert_eq!(item.bounds.origin.y, 10.0);
        assert_eq!(item.bounds.size.width, 32.0);
        assert_eq!(item.bounds.size.height, 32.0);
    }
    assert_eq!(
        render.raster.surface.pixel(101, 11),
        Some(Color::rgb(255, 0, 0))
    );
}

#[test]
fn background_image_uses_border_box_as_the_default_painting_area() {
    let document = Document::parse(
        "<!doctype html><style>\
         html, body { display:block; margin:0 }\
         #box { display:block; width:20px; height:20px;\
                border:4px solid transparent;\
                background-image:url(bg.png);\
                background-repeat:no-repeat;\
                background-position:center }\
         </style><div id=box></div>",
    );
    let url = Url::parse("https://example.test/page.html").unwrap();
    let initial = document.render_reference(DocumentRenderOptions::default());
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &url,
        ImageLimits::default(),
    );
    let key = discovery
        .resources
        .iter()
        .find(|resource| resource.key.source_snapshot == "url(bg.png)")
        .expect("background image should be discovered")
        .key
        .clone();
    let image = DecodedImage::from_pixels(40, 40, vec![Color::rgb(255, 0, 0); 40 * 40]).unwrap();
    let mut images = ImageResources::default();
    images.insert(key, image, ImageLimits::default()).unwrap();

    let render = document.render_with_images(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    let box_node = target_id(&document, "box");
    let image_item = render
        .display
        .list
        .items()
        .iter()
        .find(|item| {
            item.source == Some(box_node)
                && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
        })
        .expect("background image should be painted");
    #[allow(
        clippy::float_cmp,
        reason = "the geometry is derived from exact integral pixel values"
    )]
    {
        assert_eq!(image_item.bounds.origin.x, -6.0);
        assert_eq!(image_item.bounds.origin.y, -6.0);
    }

    // The box's 4px transparent border is part of the default border-box
    // painting area, so the centered 40px image remains visible at (1, 1).
    assert_eq!(
        render.raster.surface.pixel(1, 1),
        Some(Color::rgb(255, 0, 0))
    );
}

#[test]
fn video_element_paints_its_presented_frame() {
    let document = Document::parse(
        "<!doctype html><style>html, body { display:block; margin:0 }</style>\
         <video id=player width=64 height=48 src='movie.mp4'></video>",
    );
    let node = target_id(&document, "player");
    let media_url = Url::parse("https://example.test/movie.mp4").unwrap();
    let mut images = ImageResources::default();

    // Before playback the box paints nothing beyond the empty element.
    let initial = document.render(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
    );
    assert!(!initial.display.list.items().iter().any(|item| {
        item.source == Some(node)
            && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
    }));

    // The presentation clock publishes one 64x48 frame for the element.
    let mut frame_bytes = Vec::with_capacity(64 * 48 * 4);
    for _ in 0..64 * 48 {
        frame_bytes.extend_from_slice(&[13, 200, 60, 255]);
    }
    let frame = DecodedImage::from_rgba8(64, 48, &frame_bytes).unwrap();
    images
        .set_video_frame(node, &media_url, frame, ImageLimits::default())
        .unwrap();

    let render = document.render_with_images(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    let image_item = render
        .display
        .list
        .items()
        .iter()
        .find(|item| {
            item.source == Some(node)
                && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
        })
        .expect("the presented frame paints as an image command");
    #[allow(
        clippy::float_cmp,
        reason = "the geometry is derived from exact integral pixel values"
    )]
    {
        assert_eq!(image_item.bounds.size.width, 64.0);
        assert_eq!(image_item.bounds.size.height, 48.0);
    }
    // Layout used the frame's intrinsic size and the raster sampled it.
    assert_eq!(
        render.raster.surface.pixel(10, 10),
        Some(Color::rgb(13, 200, 60))
    );

    // Dropping the frame returns the element to its empty presentation.
    images.remove_video_frame(node);
    let cleared = document.render_with_images(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    assert!(!cleared.display.list.items().iter().any(|item| {
        item.source == Some(node)
            && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
    }));
}

#[test]
fn absolutely_positioned_img_fills_its_padding_top_placeholder() {
    // The real-world card pattern: an aspect-ratio placeholder box and an
    // absolutely positioned cover image stretched over its padding box.
    let document = Document::parse(
        "<!doctype html><style>\
         html, body { display:block; margin:0 }\
         .card { position:relative; width:200px; padding-top:56.25% }\
         .cover { position:absolute; inset:0; width:100%; height:100%; object-fit:cover }\
         </style>\
         <div class=card><img id=cover class=cover src='cover.png'></div>",
    );
    let url = Url::parse("https://example.test/page.html").unwrap();
    let initial = document.render_reference(DocumentRenderOptions::default());
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &url,
        ImageLimits::default(),
    );
    let key = discovery
        .resources
        .first()
        .expect("cover image should be discovered")
        .key
        .clone();
    let image = DecodedImage::from_pixels(64, 64, vec![Color::rgb(255, 0, 0); 64 * 64]).unwrap();
    let mut images = ImageResources::default();
    images.insert(key, image, ImageLimits::default()).unwrap();

    let render = document.render_with_images(
        DocumentRenderOptions::default(),
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        &images,
    );
    let cover = target_id(&document, "cover");
    let item = render
        .display
        .list
        .items()
        .iter()
        .find(|item| {
            item.source == Some(cover)
                && matches!(item.command, render_core::paint::DisplayCommand::Image(_))
        })
        .expect("the absolutely positioned cover must paint");
    #[allow(
        clippy::float_cmp,
        reason = "the geometry is derived from exact integral pixel values"
    )]
    {
        // Percentage padding-top resolves against the containing block width
        // (1280), so the placeholder is 200 wide and 720 tall; the cover
        // fills its padding box edge to edge. object-fit: cover on a square
        // source scales the paint up to 720x720, centered on the box.
        assert_eq!(item.bounds.origin.x, -260.0);
        assert_eq!(item.bounds.origin.y, 0.0);
        assert_eq!(item.bounds.size.width, 720.0);
        assert_eq!(item.bounds.size.height, 720.0);
    }
    // The cover fills the placeholder: the middle of the box samples red.
    assert_eq!(
        render.raster.surface.pixel(100, 56),
        Some(Color::rgb(255, 0, 0))
    );
    // object-fit must crop to the box: pixels right of the 200px-wide
    // placeholder stay unpainted even though the cover-scaled source is 720
    // wide.
    assert_ne!(
        render.raster.surface.pixel(300, 100),
        Some(Color::rgb(255, 0, 0))
    );
}

#[test]
fn inline_svg_fe_tile_repeats_inside_the_document_raster() {
    let document = Document::parse(
        r#"<!doctype html><style>html,body{display:block;margin:0;background:white}svg{display:block}</style>
        <svg width="12" height="8">
          <defs><filter id="repeat" filterUnits="userSpaceOnUse" x="0" y="0" width="12" height="8">
            <feOffset dx="0" x="1" y="1" width="4" height="4"/>
            <feTile/>
          </filter></defs>
          <rect x="2" y="2" width="2" height="2" fill="red" filter="url(#repeat)"/>
        </svg>"#,
    );
    let render = document.render_reference(DocumentRenderOptions::default());
    let surface = &render.raster.surface;
    assert_eq!(surface.pixel(2, 2), Some(Color::rgb(255, 0, 0)));
    assert_eq!(surface.pixel(6, 6), Some(Color::rgb(255, 0, 0)));
    assert_eq!(surface.pixel(10, 6), Some(Color::rgb(255, 0, 0)));
    assert_eq!(surface.pixel(5, 6), Some(Color::rgb(255, 255, 255)));
}

fn render_image_fixture(
    document: &Document,
    options: DocumentRenderOptions,
    images: &ImageResources,
) -> render_core::document::DocumentRenderOutput {
    document.render_with_images(
        options,
        DocumentBackends {
            text_measurer: &SimpleTextMeasurer,
            text_shaper: &ReferenceTextShaper,
            glyph_masks: &NoGlyphMasks,
            font_face_installer: None,
        },
        images,
    )
}

#[test]
fn multiple_background_urls_paint_independent_bottom_corners() {
    let mut document = Document::parse(
        "<!doctype html><style>
         html,body{margin:0;background:white}
         #box{width:400px;height:200px;background-color:white;
             background-image:url(left.png), url(right.png);
             background-size:14%;
             background-position:0 100%, 100% 100%;
             background-repeat:no-repeat, no-repeat}
         </style><div id=box></div>",
    );
    let options = DocumentRenderOptions::default();
    let initial = document.render_reference(options);
    let box_node = target_id(&document, "box");
    let style = &initial.styles[&box_node];
    assert_eq!(
        style.get("background-position").unwrap().css_text(),
        "0 100%, 100% 100%"
    );
    assert_eq!(
        style.get("background-repeat").unwrap().css_text(),
        "no-repeat, no-repeat"
    );
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &Url::parse("https://example.test/page.html").unwrap(),
        ImageLimits::default(),
    );
    assert_eq!(discovery.resources.len(), 2);
    let mut images = ImageResources::default();
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    for resource in discovery.resources {
        let color = if resource.key.requested_url.as_str().ends_with("left.png") {
            red
        } else {
            blue
        };
        let image = DecodedImage::from_pixels(10, 10, vec![color; 100]).unwrap();
        images
            .insert(resource.key, image, ImageLimits::default())
            .unwrap();
    }
    let output = render_image_fixture(&document, options, &images);
    let surface = &output.raster.surface;
    assert_eq!(surface.pixel(0, 144), Some(red));
    assert_eq!(surface.pixel(55, 199), Some(red));
    assert_eq!(surface.pixel(344, 144), Some(blue));
    assert_eq!(surface.pixel(399, 199), Some(blue));
    for (x, y) in [(0, 143), (56, 144), (343, 199), (200, 100), (10, 10)] {
        assert_eq!(
            surface.pixel(x, y),
            Some(Color::rgb(255, 255, 255)),
            "{x},{y}"
        );
    }

    document
        .dom_mut()
        .set_attribute(box_node, "style", "width:200px;height:100px")
        .unwrap();
    let resized = render_image_fixture(&document, options, &images);
    let surface = &resized.raster.surface;
    for (x, y, color) in [
        (0, 72, red),
        (27, 99, red),
        (172, 72, blue),
        (199, 99, blue),
        (28, 99, Color::rgb(255, 255, 255)),
        (171, 99, Color::rgb(255, 255, 255)),
        (0, 71, Color::rgb(255, 255, 255)),
    ] {
        assert_eq!(surface.pixel(x, y), Some(color), "{x},{y}");
    }
}

#[test]
fn background_layer_order_and_list_cycles_survive_dynamic_reordering() {
    // Index 1 is an intentionally empty layer. The two-entry size/position
    // lists must still cycle using the original index 2 for the third layer.
    let mut document = Document::parse(
        "<!doctype html><style>
         html,body{margin:0;background:white}
         #box{width:80px;height:60px;background-color:white;
             background-image:url(red.png), none, url(blue.png), url(./red.png);
             background-size:20px 20px, 10px 10px;
             background-position:left top, right bottom;
             background-repeat:no-repeat}
         </style><div id=box></div>",
    );
    let options = DocumentRenderOptions::default();
    let initial = document.render_reference(options);
    let box_node = target_id(&document, "box");
    let base = Url::parse("https://example.test/page.html").unwrap();
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &base,
        ImageLimits::default(),
    );
    assert_eq!(
        discovery.resources.len(),
        2,
        "same resolved URL should share a resource"
    );
    let mut images = ImageResources::default();
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    let white = Color::rgb(255, 255, 255);
    for resource in discovery.resources {
        let color = if resource.key.requested_url.as_str().ends_with("red.png") {
            red
        } else {
            blue
        };
        images
            .insert(
                resource.key,
                DecodedImage::from_pixels(4, 4, vec![color; 16]).unwrap(),
                ImageLimits::default(),
            )
            .unwrap();
    }
    let first = render_image_fixture(&document, options, &images);
    // The frontmost red layer overlaps blue; the duplicated red at index 3
    // uses the smaller second size and bottom-right position.
    assert_eq!(first.raster.surface.pixel(10, 10), Some(red));
    assert_eq!(first.raster.surface.pixel(20, 10), Some(white));
    assert_eq!(first.raster.surface.pixel(75, 55), Some(red));
    assert_eq!(first.raster.surface.pixel(69, 55), Some(white));

    document
        .dom_mut()
        .set_attribute(
            box_node,
            "style",
            "background-image:url(blue.png), url(red.png); background-position:left top, left top",
        )
        .unwrap();
    let reordered = render_image_fixture(&document, options, &images);
    assert_eq!(reordered.raster.surface.pixel(2, 2), Some(blue));
    assert_eq!(
        reordered.raster.surface.pixel(75, 55),
        Some(white),
        "removed layer must not remain visible"
    );

    document.dom_mut().set_attribute(box_node,"style","background-image:url(blue.png), url(green.png); background-position:left top, right bottom").unwrap();
    let pending = render_image_fixture(&document, options, &images);
    assert_eq!(
        pending.raster.surface.pixel(75, 55),
        Some(white),
        "unloaded replacement must not show stale red"
    );
    let new_resources = discover_images_with_styles(
        document.dom(),
        &pending.styles,
        &base,
        ImageLimits::default(),
    );
    let added = new_resources
        .resources
        .into_iter()
        .find(|image| image.key.requested_url.as_str().ends_with("green.png"))
        .unwrap();
    let green = Color::rgb(0, 255, 0);
    images
        .insert(
            added.key,
            DecodedImage::from_pixels(4, 4, vec![green; 16]).unwrap(),
            ImageLimits::default(),
        )
        .unwrap();
    let settled = render_image_fixture(&document, options, &images);
    assert_eq!(settled.raster.surface.pixel(75, 55), Some(green));
    assert_eq!(settled.raster.surface.pixel(2, 2), Some(blue));

    document
        .dom_mut()
        .set_attribute(box_node, "style", "background-image:none")
        .unwrap();
    let removed = render_image_fixture(&document, options, &images);
    assert_eq!(removed.raster.surface.pixel(2, 2), Some(white));
    assert_eq!(removed.raster.surface.pixel(75, 55), Some(white));
}

#[test]
fn mixed_gradient_and_bitmap_layers_paint_in_css_order() {
    let document = Document::parse(
        "<!doctype html><style>
         html,body{margin:0}
         #box{width:40px;height:40px;
             background-image:url(red.png),linear-gradient(blue,blue);
             background-size:10px 10px, auto;
             background-position:center, 0 0;
             background-repeat:no-repeat}
         </style><div id=box></div>",
    );
    let options = DocumentRenderOptions::default();
    let initial = document.render_reference(options);
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &Url::parse("https://example.test/page.html").unwrap(),
        ImageLimits::default(),
    );
    assert_eq!(discovery.resources.len(), 1);
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    let mut images = ImageResources::default();
    images
        .insert(
            discovery.resources[0].key.clone(),
            DecodedImage::from_pixels(4, 4, vec![red; 16]).unwrap(),
            ImageLimits::default(),
        )
        .unwrap();
    let output = render_image_fixture(&document, options, &images);
    assert_eq!(output.raster.surface.pixel(20, 20), Some(red));
    assert_eq!(output.raster.surface.pixel(2, 2), Some(blue));
}

#[test]
fn background_repeat_axes_are_independent_for_each_layer() {
    let document = Document::parse(
        "<!doctype html><style>
         html,body{margin:0;background:white}
         #box{width:40px;height:40px;
             background-image:url(red.png),url(blue.png);
             background-repeat:repeat no-repeat, repeat-y;
             background-size:10px 10px;
             background-position:left top, right top}
         </style><div id=box></div>",
    );
    let options = DocumentRenderOptions::default();
    let initial = document.render_reference(options);
    let discovery = discover_images_with_styles(
        document.dom(),
        &initial.styles,
        &Url::parse("https://example.test/page.html").unwrap(),
        ImageLimits::default(),
    );
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    let white = Color::rgb(255, 255, 255);
    let mut images = ImageResources::default();
    for resource in discovery.resources {
        let color = if resource.key.requested_url.as_str().ends_with("red.png") {
            red
        } else {
            blue
        };
        images
            .insert(
                resource.key,
                DecodedImage::from_pixels(4, 4, vec![color; 16]).unwrap(),
                ImageLimits::default(),
            )
            .unwrap();
    }
    let output = render_image_fixture(&document, options, &images);
    for (x, y, color) in [
        (0, 0, red),
        (20, 9, red),
        (39, 9, red),
        (39, 10, blue),
        (30, 39, blue),
        (29, 39, white),
        (0, 10, white),
    ] {
        assert_eq!(output.raster.surface.pixel(x, y), Some(color), "{x},{y}");
    }
}
