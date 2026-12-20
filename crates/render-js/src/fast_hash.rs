//! A small non-cryptographic hasher for the engine's internal string-keyed maps.
//!
//! Object property names and environment binding names are short strings hashed
//! on every member read and identifier lookup. The standard hasher is built for
//! adversarial resistance; here a single multiply per eight-byte word (with a
//! rotate between words so block order still matters) is enough to spread the
//! short keys and avoids a serial multiply per byte.

use std::hash::Hasher;

#[derive(Clone, Copy)]
pub(crate) struct StringHasher(u64);

impl Default for StringHasher {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for StringHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = self.0;
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            let Ok(word) = <[u8; 8]>::try_from(chunk) else {
                unreachable!("chunks_exact(8) yields eight-byte chunks");
            };
            hash ^= u64::from_ne_bytes(word);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3).rotate_left(29);
        }
        for &byte in chunks.remainder() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}
