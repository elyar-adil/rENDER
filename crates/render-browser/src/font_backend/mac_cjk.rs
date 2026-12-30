//! Discover actual Simplified Chinese faces in the macOS system font roots.
//!
//! The directory and file names are discovery hints, never face metadata. A
//! TTC's members are enumerated and their own Unicode name/OS/2/cmap tables
//! identify regional family, weight, style and coverage. This avoids assuming
//! that the third member of an Apple collection is SC, or that a particular
//! macOS version still ships `PingFang` at a particular path.
//!
//! Only likely CJK sfnts are opened, from the standard system-wide font
//! roots; this is not an unbounded scan of a user's home directory. The same
//! parser already used by the rasterizer supplies the metadata. Font bytes
//! and outlines are not retained by discovery.

use super::{Coverage, Face, FaceSlot, Family, FontFile, InstalledFaces, LazyFace};
use render_core::layout::FontStyle;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use ttf_parser::{Face as SfntFace, PlatformId, name_id};

const MAX_DIR_DEPTH: usize = 3;
const MAX_ENTRIES: usize = 4096;
const MAX_FONT_FILES: usize = 128;
const MAX_FONT_BYTES: u64 = 192 * 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 512 * 1024 * 1024;
const MAX_COLLECTION_MEMBERS: u32 = 128;
const MAX_FACES: usize = 64;

struct CjkFamily {
    name: &'static str,
    // Accepted names from the sfnt family records, not arbitrary substring
    // matches on the pathname or regional suffix guesses.
    names: &'static [&'static str],
}

const FAMILIES: &[CjkFamily] = &[
    CjkFamily {
        name: "PingFang SC",
        names: &["PingFang SC", "PingFangSC", "苹方-简", "苹方 简"],
    },
    CjkFamily {
        name: "Hiragino Sans GB",
        names: &["Hiragino Sans GB", "冬青黑体简体中文"],
    },
    CjkFamily {
        name: "Heiti SC",
        names: &["Heiti SC", "STHeiti SC", "STHeitiSC", "黑体-简", "黑体 简"],
    },
    CjkFamily {
        name: "Noto Sans CJK SC",
        names: &["Noto Sans CJK SC", "Noto Sans SC"],
    },
    CjkFamily {
        name: "Source Han Sans SC",
        names: &["Source Han Sans SC", "Source Han Sans CN", "思源黑体"],
    },
];

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '-' | '_' | '.'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn candidate_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    if !["ttf", "ttc", "otf", "otc"]
        .iter()
        .any(|ext| extension.eq_ignore_ascii_case(ext))
    {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let key = normalize(stem);
    [
        "pingfang",
        "hiraginosansgb",
        "heiti",
        "stheiti",
        "notosanscjk",
        "notosanssc",
        "sourcehansans",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
}

fn visit_directory(root: &Path, depth: usize, budget: &mut usize, paths: &mut BTreeSet<PathBuf>) {
    if depth > MAX_DIR_DEPTH || *budget == 0 || paths.len() >= MAX_FONT_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    // Bound even enumeration (including non-font entries) and avoid following
    // directory symlinks. Canonicalizing files deduplicates system aliases.
    let mut entries: Vec<_> = entries.take(*budget).filter_map(Result::ok).collect();
    *budget = budget.saturating_sub(entries.len());
    entries.sort_unstable_by_key(fs::DirEntry::file_name);
    for entry in entries {
        if paths.len() >= MAX_FONT_FILES {
            return;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            visit_directory(&path, depth + 1, budget, paths);
        } else if candidate_path(&path)
            && let Ok(path) = path.canonicalize()
            && let Ok(metadata) = path.metadata()
            && metadata.is_file()
            && metadata.len() <= MAX_FONT_BYTES
        {
            paths.insert(path);
        }
    }
}

fn decode_name(name: ttf_parser::name::Name<'_>) -> Option<String> {
    if name.name.is_empty() || name.name.len() > 512 {
        return None;
    }
    // Modern Mac fonts also carry Unicode family records. An older Mac Roman
    // record needs no transcoding when it is pure ASCII (e.g. Hiragino).
    let decoded = if name.is_unicode() && name.name.len().is_multiple_of(2) {
        let words: Vec<_> = name
            .name
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes)
            .collect();
        String::from_utf16(&words).ok()?
    } else if name.platform_id == PlatformId::Macintosh && name.name.is_ascii() {
        std::str::from_utf8(name.name).ok()?.to_owned()
    } else {
        return None;
    };
    let decoded = decoded.trim();
    (!decoded.is_empty() && !decoded.chars().any(char::is_control)).then(|| decoded.to_owned())
}

fn family_index(face: &SfntFace<'_>) -> Option<usize> {
    let names: Vec<_> = face
        .names()
        .into_iter()
        .filter(|name| {
            matches!(
                name.name_id,
                name_id::FAMILY | name_id::TYPOGRAPHIC_FAMILY | name_id::WWS_FAMILY
            )
        })
        .filter_map(decode_name)
        .map(|name| normalize(&name))
        .collect();
    match_family_names(&names)
}

fn match_family_names(names: &[String]) -> Option<usize> {
    FAMILIES.iter().position(|family| {
        family.names.iter().any(|name| {
            let key = normalize(name);
            names.iter().any(|candidate| {
                // Some family records include the individual family weight,
                // e.g. the legacy Hiragino W3/W6 family split. Accept only
                // explicit style suffixes, never "SC" inferred from a TTC index.
                candidate == &key
                    || candidate.strip_prefix(&key).is_some_and(|suffix| {
                        matches!(
                            suffix,
                            "w3" | "w6" | "regular" | "light" | "medium" | "semibold" | "bold"
                        )
                    })
            })
        })
    })
}

fn face_style(face: &SfntFace<'_>) -> FontStyle {
    if face.is_italic() {
        FontStyle::Italic
    } else if face.is_oblique() {
        FontStyle::Oblique(face.italic_angle().unwrap_or(-14.0).abs())
    } else {
        FontStyle::Normal
    }
}

/// Metadata, cmap, and a shared lazy file handle. No decoded outline.
struct DiscoveredFace {
    family: usize,
    face: Face,
    file: Arc<FontFile>,
    index: u32,
    coverage: Coverage,
    local_names: Vec<String>,
}

/// Read at most the remaining discovery byte budget, even if a file changed
/// between metadata and open. One buffer serves every member of the TTC.
fn read_candidate(path: &Path, scanned_bytes: &mut u64) -> Option<Vec<u8>> {
    let metadata = path.metadata().ok()?;
    let limit = MAX_FONT_BYTES.min(MAX_SCAN_BYTES.saturating_sub(*scanned_bytes));
    if metadata.len() > limit {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).ok()?);
    let result = file.take(limit.saturating_add(1)).read_to_end(&mut bytes);
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    *scanned_bytes = scanned_bytes.saturating_add(read);
    (result.is_ok() && read <= limit).then_some(bytes)
}

fn discover(roots: &[&Path]) -> Vec<DiscoveredFace> {
    let mut paths = BTreeSet::new();
    let mut budget = MAX_ENTRIES;
    for root in roots {
        visit_directory(root, 0, &mut budget, &mut paths);
    }
    let mut discovered: Vec<DiscoveredFace> = Vec::new();
    let started = std::time::Instant::now();
    let mut scanned_bytes = 0_u64;
    let mut scanned_files = 0_usize;
    for path in paths {
        if discovered.len() >= MAX_FACES {
            break;
        }
        let Some(bytes) = read_candidate(&path, &mut scanned_bytes) else {
            continue;
        };
        scanned_files += 1;
        // A corrupt TTC cannot enlarge the work beyond this fixed ceiling.
        let count = ttf_parser::fonts_in_collection(&bytes).unwrap_or(1);
        if count > MAX_COLLECTION_MEMBERS {
            continue;
        }
        let file = Arc::new(FontFile::new(path));
        for index in 0..count {
            if discovered.len() >= MAX_FACES {
                break;
            }
            let Ok(parsed) = SfntFace::parse(&bytes, index) else {
                continue;
            };
            let Some(family) = family_index(&parsed) else {
                continue;
            };
            // The family name identifies the regional design; the cmap must
            // independently establish that it really covers ordinary SC text.
            // Avoid choosing Latin-only companion faces or other TTC members.
            if !['中', '国', '汉', '语']
                .into_iter()
                .all(|ch| parsed.glyph_index(ch).is_some_and(|glyph| glyph.0 != 0))
                || parsed.width() != ttf_parser::Width::Normal
                || parsed.tables().os2.is_none()
            {
                continue;
            }
            let weight = parsed.weight().to_number();
            if !(1..=1000).contains(&weight) {
                continue;
            }
            let face = Face::new(weight, face_style(&parsed));
            if discovered
                .iter()
                .any(|old| old.family == family && old.face == face)
            {
                continue;
            }
            let mut local_names: Vec<_> = parsed
                .names()
                .into_iter()
                .filter(|name| {
                    matches!(name.name_id, name_id::FULL_NAME | name_id::POST_SCRIPT_NAME)
                })
                .filter_map(decode_name)
                .collect();
            local_names.sort_unstable();
            local_names.dedup();
            discovered.push(DiscoveredFace {
                family,
                face,
                file: Arc::clone(&file),
                index,
                coverage: Coverage::of_face(&parsed),
                local_names,
            });
        }
    }
    if std::env::var_os("RENDER_DEBUG_FONTS").is_some() {
        eprintln!(
            "font-backend CJK discovery files={scanned_files} bytes={scanned_bytes} faces={} elapsed_us={}",
            discovered.len(),
            started.elapsed().as_micros(),
        );
    }
    discovered
}

/// Prefer genuine regional text before Arial Unicode's regular-only
/// fallback, while preserving existing Latin and other platform priorities.
pub(super) fn install(
    installed: &mut InstalledFaces,
    roots: &[&Path],
    family_index: &mut HashMap<&'static str, usize>,
) {
    let discovered = append_families(installed, roots, family_index);
    let insert_at = installed
        .fallback
        .iter()
        .position(|&index| installed.families[index].name == "Arial Unicode MS")
        .unwrap_or(installed.fallback.len());
    drop(installed.fallback.splice(insert_at..insert_at, discovered));
}

/// Install families in stable regional order. When `PingFang` is absent,
/// explicit legacy family aliases use a genuine SC family that supplies
/// regular and heavier faces, not a regular-only Latin/Unicode fallback.
fn append_families(
    installed: &mut InstalledFaces,
    roots: &[&Path],
    family_index: &mut HashMap<&'static str, usize>,
) -> Vec<usize> {
    let mut discovered = discover(roots);
    discovered.sort_by_key(|face| (face.family, face.face.weight));
    let mut capable = Vec::new();
    let mut regular_only = Vec::new();
    let mut others = Vec::new();
    for (kind, config) in FAMILIES.iter().enumerate() {
        let Some(index) = discovered.iter().position(|face| face.family == kind) else {
            continue;
        };
        let end = discovered[index..]
            .iter()
            .position(|face| face.family != kind)
            .map_or(discovered.len(), |offset| index + offset);
        let faces = discovered.drain(index..end);
        let family = installed.families.len();
        let mut entries = Vec::new();
        let mut slots = Vec::new();
        let mut names = Vec::new();
        for face in faces {
            if std::env::var_os("RENDER_DEBUG_FONTS").is_some() {
                eprintln!(
                    "font-backend CJK family={} weight={} style={:?} {} index={}",
                    config.name,
                    face.face.weight,
                    face.face.style,
                    face.file.path.display(),
                    face.index,
                );
            }
            entries.push(face.face);
            slots.push(FaceSlot::Lazy(Arc::new(LazyFace {
                file: face.file,
                collection_index: face.index,
                coverage: face.coverage,
                font: OnceLock::new(),
            })));
            names.push(face.local_names);
        }
        let has_weight = |predicate: fn(u16) -> bool| {
            entries
                .iter()
                .any(|face| face.style == FontStyle::Normal && predicate(face.weight))
        };
        if has_weight(|weight| (300..=500).contains(&weight)) {
            if has_weight(|weight| weight >= 600) {
                capable.push(family);
            } else {
                regular_only.push(family);
            }
        } else {
            others.push(family);
        }
        installed.families.push(Family {
            name: config.name.to_owned(),
            aliases: config
                .names
                .iter()
                .map(|name| name.to_lowercase())
                .collect(),
            generics: Vec::new(),
            faces: entries,
        });
        family_index.insert(config.name, family);
        installed.loaded.push(slots);
        installed.local_names.push(names);
    }
    capable.append(&mut regular_only);
    capable.append(&mut others);
    if let Some(&preferred) = capable.first() {
        let aliases = &[
            ("PingFang SC", &["pingfang sc", "pingfang", "苹方-简"][..]),
            ("Hiragino Sans GB", &["hiragino sans gb"][..]),
            ("Heiti SC", &["heiti sc", "stheiti", "黑体-简"][..]),
            (
                "Noto Sans CJK SC",
                &["noto sans cjk sc", "noto sans sc"][..],
            ),
            (
                "Source Han Sans SC",
                &["source han sans sc", "思源黑体"][..],
            ),
        ];
        for (family, names) in aliases {
            let target = family_index.get(family).copied().unwrap_or(preferred);
            for &alias in *names {
                let aliases = &mut installed.families[target].aliases;
                if !aliases.iter().any(|name| name == alias) {
                    aliases.push(alias.to_owned());
                }
            }
        }
    }
    capable
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font_backend::{SystemFontBackend, has_glyph};
    use render_core::layout::{FontRequest, PhysicalPoint};
    use render_core::paint::{Color, GlyphMaskProvider, TextShaper};

    /// Test through the actual font matcher, shape and raster entry points,
    /// rather than checking only the discovery metadata.
    fn assert_real_weight_pair(backend: &SystemFontBackend, family: &str) {
        let mut masks = Vec::new();
        assert_eq!(backend.eager_face_count(), 0);
        for weight in [400, 600] {
            let request = FontRequest {
                family,
                weight,
                ..FontRequest::initial()
            };
            let instance = backend.resolve(&request);
            let matched = backend.with_state(|state| {
                state
                    .table
                    .face_for(&instance.walk, '汉', |family, face| {
                        has_glyph(state.loaded, family, face, '汉')
                    })
                    .expect("real SC face")
            });
            if weight == 600 {
                assert!(matched.weight >= 600, "{matched:?}");
            } else {
                assert!(matched.weight <= 500, "{matched:?}");
            }
            assert!(!matched.embolden, "a real weight must not be dilated");
            let run = backend.shape_font(
                "汉",
                &request,
                18.0,
                PhysicalPoint { x: 0.0, y: 0.0 },
                Color::BLACK,
            );
            assert_eq!(run.glyphs.len(), 1);
            let mask = backend
                .mask(run.font, run.glyphs[0].glyph, 18.0)
                .expect("painted glyph");
            let (real, embolden, _) = backend
                .face_for(&instance, '汉')
                .expect("decode selected CJK face");
            let (_, raw) = real.rasterize('汉', 18.0);
            assert!(!embolden);
            assert_eq!(mask.coverage, raw, "no synthetic dilation");
            assert!(raw.iter().any(|&alpha| alpha != 0));
            masks.push(raw);
        }
        assert_ne!(masks[0], masks[1], "the glyph has distinct real weights");
        assert_eq!(backend.eager_face_count(), 2);
    }

    #[test]
    fn regional_names_are_not_inferred_from_the_collection_filename() {
        for (family, expected) in [
            ("PingFang SC Regular", Some(0)),
            ("Hiragino Sans GB W6", Some(1)),
            ("STHeitiSC-Medium", Some(2)),
            ("Heiti SC Light", Some(2)),
            ("STHeitiTC-Medium", None),
            ("PingFang TC", None),
            ("PingFang HK", None),
            ("Hiragino Sans W6", None),
            ("Noto Sans CJK JP", None),
        ] {
            assert_eq!(
                match_family_names(&[normalize(family)]),
                expected,
                "{family}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_real_sc_metadata_only_keeps_no_resident_file_or_outline() {
        let mut installed = InstalledFaces::default();
        install(
            &mut installed,
            &[Path::new("/usr/share/fonts/opentype/noto")],
            &mut HashMap::new(),
        );
        assert_eq!(installed.loaded[0].len(), 2);
        for slot in &installed.loaded[0] {
            let FaceSlot::Lazy(face) = slot else {
                panic!("lazy discovery")
            };
            assert!(face.font.get().is_none());
            assert!(face.file.bytes.lock().unwrap().upgrade().is_none());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lazy_members_share_one_raw_collection_without_eager_residency() {
        let file = FontFile::new(PathBuf::from(
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ));
        let first = file.bytes().expect("real collection");
        let second = file.bytes().expect("same collection");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(SfntFace::parse(&first, 0).is_ok()); // JP
        assert!(SfntFace::parse(&second, 2).is_ok()); // SC
        drop(first);
        drop(second);
        assert!(file.bytes.lock().unwrap().upgrade().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_ttc_members_supply_correct_sc_family_and_distinct_weights() {
        // The standard Linux CI setup provides Noto's actual multinational
        // TTCs. Exercise the macOS metadata discovery itself on these files,
        // bypassing Linux's fixed platform table entirely.
        let mut installed = InstalledFaces::default();
        install(
            &mut installed,
            &[Path::new("/usr/share/fonts/opentype/noto")],
            &mut HashMap::new(),
        );
        assert_eq!(installed.fallback, [0]);
        assert_eq!(installed.families[0].name, "Noto Sans CJK SC");
        assert_eq!(
            installed.families[0]
                .faces
                .iter()
                .map(|face| face.weight)
                .collect::<Vec<_>>(),
            [400, 700],
        );
        for slot in &installed.loaded[0] {
            let FaceSlot::Lazy(face) = slot else {
                panic!("lazy TTC")
            };
            let bytes = fs::read(&face.file.path).unwrap();
            let parsed = SfntFace::parse(&bytes, face.collection_index).unwrap();
            assert_eq!(face.collection_index, 2);
            assert_eq!(family_index(&parsed), Some(3));
            // The same collection's Japanese face cannot be called SC.
            assert!(family_index(&SfntFace::parse(&bytes, 0).unwrap()).is_none());
            assert!(face.coverage.contains('汉'));
        }
        let backend = SystemFontBackend::from_installed(installed);
        // PingFang is absent. Its alias must select the actual Noto
        // collection's matching weight, not synthesize from regular.
        assert_real_weight_pair(&backend, "PingFang SC, sans-serif");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_macos_system_cjk_uses_genuine_sc_weight_pair() {
        let backend = SystemFontBackend::load().expect("macOS system fonts");
        // If no complete CJK family is installed, the fallback remains
        // visible and the test states the host limitation rather than
        // pretending that real outlines are available.
        if !backend.installed.families.iter().any(|family| {
            FAMILIES.iter().any(|config| config.name == family.name)
                && family.faces.iter().any(|face| face.weight <= 500)
                && family.faces.iter().any(|face| face.weight >= 600)
        }) {
            eprintln!("macOS runner has no complete supported SC system font family");
            return;
        }
        let preferred = backend
            .installed
            .fallback
            .iter()
            .find_map(|&index| {
                let family = &backend.installed.families[index];
                (FAMILIES.iter().any(|config| config.name == family.name)
                    && family.faces.iter().any(|face| face.weight <= 500)
                    && family.faces.iter().any(|face| face.weight >= 600))
                .then_some(family.name.as_str())
            })
            .expect("real SC font family in fallback");
        assert_real_weight_pair(&backend, preferred);
    }

    #[test]
    fn empty_system_root_has_no_phantom_faces() {
        let mut installed = InstalledFaces::default();
        let fallback = append_families(&mut installed, &[], &mut HashMap::new());
        assert_eq!(fallback, [] as [usize; 0]);
        assert_eq!(installed.loaded.len(), 0);
        assert_eq!(installed.families, [] as [Family; 0]);
    }
}
