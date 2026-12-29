fn main() {
    let liberation = ["/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf", "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf"].into_iter().find(|path| std::path::Path::new(path).is_file()).unwrap();
    let mut count=0usize;
    for file in ["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                 "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
                 "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
                 "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
                 "/usr/share/fonts/truetype/dejavu/DejaVuSans-Oblique.ttf",liberation] {
        let bytes=std::fs::read(file).unwrap();
        let old=upstream::Font::from_bytes(bytes.as_slice(),upstream::FontSettings {load_substitutions:false,..Default::default()}).unwrap();
        let new=candidate::Font::from_bytes_lazy(bytes.as_slice(),candidate::FontSettings {load_substitutions:false,..Default::default()}).unwrap();
        assert_eq!(old.glyph_count(),new.glyph_count());
        for id in 0..old.glyph_count() {
            for px in [7.25,16.0,31.5] {
                let (a,ma)=old.rasterize_indexed(id,px); let (b,mb)=new.rasterize_indexed(id,px);
                assert_eq!((a.xmin,a.ymin,a.width,a.height,a.advance_width.to_bits(),a.advance_height.to_bits(),a.bounds.xmin.to_bits(),a.bounds.ymin.to_bits(),a.bounds.width.to_bits(),a.bounds.height.to_bits()),
                (b.xmin,b.ymin,b.width,b.height,b.advance_width.to_bits(),b.advance_height.to_bits(),b.bounds.xmin.to_bits(),b.bounds.ymin.to_bits(),b.bounds.width.to_bits(),b.bounds.height.to_bits()),"{file} {id} {px}");
                assert_eq!(ma,mb,"{file} {id} {px}");
                assert_eq!(new.advance_width_indexed(id,px).to_bits(),a.advance_width.to_bits());
            }
            let (_,a)=old.rasterize_indexed_subpixel(id,13.5); let (_,b)=new.rasterize_indexed_subpixel(id,13.5);
            assert_eq!(a,b,"{file} {id} subpixel");
        }
        count+=old.glyph_count() as usize; println!("{file}: {} glyphs exact",old.glyph_count());
    }
    println!("UPSTREAM EXACT {count} glyph indices, three raster sizes + subpixel");
}
