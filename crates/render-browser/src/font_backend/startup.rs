//! Bounded SFNT/TTC installed-font metadata reads.
//!
//! This is a conservative fast path for the platform-declared, trusted files.
//! Unknown structures, duplicate/unsorted directories, oversized tables or
//! changing files fall back to the existing full-file parser. Only the
//! mandatory head/hhea/maxp and cmap tables are needed for startup coverage;
//! the actual glyph/outline path still reads and decodes the original file.
use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use ttf_parser::{Face, RawFaceTables};

const MAX_RECORDS: usize = 256;
const MAX_REQUIRED_TABLE: usize = 4 * 1024;
pub(super) const MAX_CMAP_BYTES: usize = 256 * 1024;
const SFNT_HEADER: usize = 12;
const TABLE_RECORD: usize = 16;

pub(super) struct Snapshot {
    pub(super) cmap: Option<Box<[u8]>>,
    pub(super) bytes_read: usize,
    #[cfg(test)]
    pub(super) glyph_count: u16,
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        data.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        data.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn face_magic(data: &[u8]) -> bool {
    matches!(data.get(..4), Some(b"OTTO" | b"true" | b"\0\x01\0\0"))
}

struct Reader<R> {
    inner: R,
    length: u64,
    bytes_read: usize,
}

impl<R: Read + Seek> Reader<R> {
    fn read(&mut self, offset: u64, len: usize) -> Option<Vec<u8>> {
        if offset.checked_add(u64::try_from(len).ok()?)? > self.length {
            return None;
        }
        self.inner.seek(SeekFrom::Start(offset)).ok()?;
        let mut bytes = vec![0; len];
        self.inner.read_exact(&mut bytes).ok()?;
        self.bytes_read = self.bytes_read.checked_add(len)?;
        Some(bytes)
    }
    fn table(&mut self, range: (u64, usize), cap: usize) -> Option<Vec<u8>> {
        if range.1 > cap {
            return None;
        }
        self.read(range.0, range.1)
    }
}

fn parse<R: Read + Seek>(inner: R, length: u64, index: u32) -> Option<Snapshot> {
    let mut reader = Reader {
        inner,
        length,
        bytes_read: 0,
    };
    let first = reader.read(0, SFNT_HEADER)?;
    let (face_offset, header) = if first.get(..4)? == b"ttcf" {
        let count = u64::from(u32_at(&first, 8)?);
        let index = u64::from(index);
        if index >= count {
            return None;
        }
        let offsets_end = 12_u64.checked_add(count.checked_mul(4)?)?;
        if offsets_end > length {
            return None;
        }
        let offset = u64::from(u32_at(
            &reader.read(12_u64.checked_add(index.checked_mul(4)?)?, 4)?,
            0,
        )?);
        // Match the existing raw parser: a face cannot overlap the offset list.
        if offset < offsets_end {
            return None;
        }
        (offset, reader.read(offset, SFNT_HEADER)?)
    } else {
        if index != 0 {
            return None;
        }
        (0, first)
    };
    if !face_magic(&header) {
        return None;
    }
    let count = usize::from(u16_at(&header, 4)?);
    if count == 0 || count > MAX_RECORDS {
        return None;
    }
    let records = reader.read(
        face_offset.checked_add(SFNT_HEADER as u64)?,
        count.checked_mul(TABLE_RECORD)?,
    )?;
    let mut previous: Option<[u8; 4]> = None;
    let (mut head, mut hhea, mut maxp, mut cmap) = (None, None, None, None);
    for record in records.as_chunks::<TABLE_RECORD>().0 {
        let tag: [u8; 4] = record[..4].try_into().ok()?;
        // The full parser accepts some unusual directories. Don't silently
        // change its duplicate-tag or unsorted directory behavior.
        if previous.is_some_and(|prior| prior >= tag) {
            return None;
        }
        previous = Some(tag);
        let offset = u64::from(u32_at(record, 8)?);
        let len = usize::try_from(u32_at(record, 12)?).ok()?;
        let end = offset.checked_add(u64::try_from(len).ok()?)?;
        if end > length {
            return None;
        }
        match &tag {
            b"head" => head = Some((offset, len)),
            b"hhea" => hhea = Some((offset, len)),
            b"maxp" => maxp = Some((offset, len)),
            b"cmap" => cmap = Some((offset, len)),
            _ => {}
        }
    }
    let head = reader.table(head?, MAX_REQUIRED_TABLE)?;
    let hhea = reader.table(hhea?, MAX_REQUIRED_TABLE)?;
    let maxp = reader.table(maxp?, MAX_REQUIRED_TABLE)?;
    let cmap = match cmap {
        Some(range) => Some(reader.table(range, MAX_CMAP_BYTES)?),
        None => None,
    };
    // Use the same parser's mandatory-table validation instead of duplicating
    // the semantics. Optional outline/metric tables cannot affect this cmap.
    let face = Face::from_raw_tables(RawFaceTables {
        head: &head,
        hhea: &hhea,
        maxp: &maxp,
        cmap: cmap.as_deref(),
        ..RawFaceTables::default()
    })
    .ok()?;
    let valid_cmap = face.tables().cmap.is_some();
    #[cfg(test)]
    let glyph_count = face.number_of_glyphs();
    Some(Snapshot {
        cmap: if valid_cmap {
            cmap.map(Vec::into_boxed_slice)
        } else {
            None
        },
        bytes_read: reader.bytes_read,
        #[cfg(test)]
        glyph_count,
    })
}

fn same_file_state(before: &Metadata, after: &Metadata) -> bool {
    before.len() == after.len()
        && before
            .modified()
            .ok()
            .zip(after.modified().ok())
            .is_some_and(|(a, b)| a == b)
}

pub(super) fn read_snapshot(path: &Path, index: u32) -> Option<Snapshot> {
    let mut file = File::open(path).ok()?;
    let before = file.metadata().ok()?;
    if !before.is_file() {
        return None;
    }
    let result = parse(&mut file, before.len(), index)?;
    let after = file.metadata().ok()?;
    same_file_state(&before, &after).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use ttf_parser::Tag;
    const FIXTURE: &[u8] =
        include_bytes!("../../../render-core/tests/fixtures/render-test-webfont.ttf");

    fn verify(bytes: &[u8], index: u32) {
        let expected = Face::parse(bytes, index).unwrap();
        let found = parse(Cursor::new(bytes), bytes.len() as u64, index).unwrap();
        assert_eq!(found.glyph_count, expected.number_of_glyphs());
        assert_eq!(
            found.cmap.as_deref(),
            expected.raw_face().table(Tag::from_bytes(b"cmap"))
        );
        assert!(found.bytes_read <= bytes.len());
    }

    #[test]
    fn sfnt_and_collection_required_metadata_are_exact() {
        verify(FIXTURE, 0);
        let count = usize::from(u16_at(FIXTURE, 4).unwrap());
        // Build a valid two-face TTC by relocating each SFNT directory.
        let mut ttc = b"ttcf\0\x01\0\0\0\0\0\x02".to_vec();
        let first = 20u32;
        let second = first + u32::try_from(FIXTURE.len()).unwrap();
        ttc.extend_from_slice(&first.to_be_bytes());
        ttc.extend_from_slice(&second.to_be_bytes());
        for offset in [first, second] {
            let mut copy = FIXTURE.to_vec();
            for i in 0..count {
                let at = SFNT_HEADER + i * TABLE_RECORD + 8;
                let old = u32_at(&copy, at).unwrap();
                copy[at..at + 4].copy_from_slice(&(old + offset).to_be_bytes());
            }
            ttc.extend_from_slice(&copy);
        }
        verify(&ttc, 0);
        verify(&ttc, 1);
        assert!(parse(Cursor::new(&ttc), ttc.len() as u64, 2).is_none());
        assert!(parse(Cursor::new(FIXTURE), FIXTURE.len() as u64, 1).is_none());
    }

    #[test]
    fn malformed_duplicate_unsorted_oversized_tables_take_original_fallback() {
        let reject =
            |bytes: &[u8]| assert!(parse(Cursor::new(bytes), bytes.len() as u64, 0).is_none());
        reject(&FIXTURE[..8]);
        reject(&FIXTURE[..20]);
        let mut bytes = FIXTURE.to_vec();
        bytes[4..6].copy_from_slice(&257u16.to_be_bytes());
        reject(&bytes);
        let mut bytes = FIXTURE.to_vec();
        let tag = bytes[12..16].to_vec();
        bytes[28..32].copy_from_slice(&tag);
        reject(&bytes);
        let mut bytes = FIXTURE.to_vec();
        let first = bytes[12..28].to_vec();
        let second = bytes[28..44].to_vec();
        bytes[12..28].copy_from_slice(&second);
        bytes[28..44].copy_from_slice(&first);
        reject(&bytes);
        let count = usize::from(u16_at(FIXTURE, 4).unwrap());
        let cmap = (0..count)
            .map(|i| 12 + i * 16)
            .find(|at| &FIXTURE[*at..*at + 4] == b"cmap")
            .unwrap();
        let mut bytes = FIXTURE.to_vec();
        bytes.resize(MAX_CMAP_BYTES + FIXTURE.len() + 1, 0);
        bytes[cmap + 12..cmap + 16]
            .copy_from_slice(&(u32::try_from(MAX_CMAP_BYTES).unwrap() + 1).to_be_bytes());
        reject(&bytes);
        let mut bytes = FIXTURE.to_vec();
        bytes[cmap + 8..cmap + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        reject(&bytes);
    }
    #[test]
    fn changing_file_metadata_and_truncated_read_reject_fast_path() {
        use std::io::Write;
        let path = std::env::temp_dir().join(format!(
            "render-font-startup-{}-{}.ttf",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(FIXTURE).unwrap();
        file.flush().unwrap();
        let before = file.metadata().unwrap();
        let snapshot = read_snapshot(&path, 0).unwrap();
        assert!(snapshot.cmap.is_some());
        file.write_all(&[0]).unwrap();
        file.flush().unwrap();
        let after = file.metadata().unwrap();
        assert!(!same_file_state(&before, &after));
        drop(file);
        std::fs::remove_file(path).unwrap();
        // A nominally valid file size does not hide an incomplete actual read.
        assert!(parse(Cursor::new(&FIXTURE[..20]), FIXTURE.len() as u64, 0).is_none());
    }
}
