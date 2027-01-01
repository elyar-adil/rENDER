"""Deterministically partition compressed locale records at record boundaries.

Every individual slice retains its original byte offsets. Runtime only loads
a single compressed record; no global concatenation or eager allocation.
"""
from pathlib import Path
import hashlib

MAX_CHUNK = 192 * 1024

def write_chunks(directory: Path, stem: str, records, max_chunk=MAX_CHUNK):
    chunk_dir = directory / f"{stem}_chunks"
    chunk_dir.mkdir(parents=True, exist_ok=True)
    for old in chunk_dir.glob("*.zlib"):
        old.unlink()

    current = bytearray()
    offset = 0
    starts = []
    digest = hashlib.sha256()

    def flush():
        nonlocal offset
        if not current:
            return
        name = f"{len(starts):03}.zlib"
        (chunk_dir / name).write_bytes(current)
        starts.append((offset, name))
        offset += len(current)
        current.clear()

    for record in records:
        if not record or len(record) > max_chunk:
            raise ValueError(f"record exceeds compressed chunk limit: {len(record)}")
        if len(current) + len(record) > max_chunk:
            flush()
        digest.update(record)
        current.extend(record)
    flush()
    (directory / f"{stem}_chunks.rs").write_text(
        "// Generated from Unicode CLDR 48. Do not edit.\n"
        f"pub(super) const CHUNKS: &[(usize, &[u8])] = &[\n"
        + "".join(
            f'    ({start:_}, include_bytes!("{stem}_chunks/{name}")),\n'
            for start, name in starts
        )
        + "];\n",
        encoding="utf8",
    )
    return offset, digest.hexdigest(), len(starts)


def existing_records(path: Path, index: Path):
    """Verify legacy bytes and extract exact compressed record boundaries."""
    import re
    data = path.read_bytes()
    records = set()
    for start, end in re.findall(r'^\s*\("[^"]+", ([\d_]+), ([\d_]+), [\d_]+\),$', index.read_text(), re.MULTILINE):
        records.add((int(start.replace("_", "")), int(end.replace("_", ""))))
    offset = 0
    for start, end in sorted(records):
        if start != offset or not start < end <= len(data):
            raise ValueError("compressed records do not exactly cover legacy data")
        yield data[start:end]
        offset = end
    if offset != len(data):
        raise ValueError("trailing data after final compressed record")


if __name__ == "__main__":
    import argparse
    p = argparse.ArgumentParser()
    p.add_argument("directory", type=Path)
    p.add_argument("--stem", default="date_data")
    a = p.parse_args()
    path = a.directory / f"{a.stem}.zlib"
    index = a.directory / f"{a.stem}_index.rs"
    offset, digest, count = write_chunks(a.directory, a.stem, existing_records(path, index))
    assert offset == path.stat().st_size
    assert digest == hashlib.sha256(path.read_bytes()).hexdigest()
    print(f"{offset} bytes {count} chunks SHA256 {digest}")
