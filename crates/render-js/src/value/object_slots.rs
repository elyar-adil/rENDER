//! Storage for the generational object arena. Fixed-size blocks avoid copying
//! every live object or reserving twice the heap at a vector growth boundary.

use super::JsObject;

#[derive(Debug, Default)]
pub(crate) struct ObjectSlots {
    blocks: Vec<Vec<JsObject>>,
    len: usize,
}

impl ObjectSlots {
    // Up to one partial block per heap. Keeping this a power of two lets
    // indexed reads use a shift and a mask for the block and slot.
    const BLOCK: usize = 1024;

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn push(&mut self, value: JsObject) {
        if self.len.is_multiple_of(Self::BLOCK) {
            self.blocks.push(Vec::with_capacity(Self::BLOCK));
        }
        self.blocks[self.len / Self::BLOCK].push(value);
        self.len += 1;
    }

    #[inline]
    pub(super) fn get(&self, index: usize) -> Option<&JsObject> {
        self.blocks
            .get(index / Self::BLOCK)?
            .get(index % Self::BLOCK)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: usize) -> Option<&mut JsObject> {
        self.blocks
            .get_mut(index / Self::BLOCK)?
            .get_mut(index % Self::BLOCK)
    }

    pub(super) fn iter_from(&self, base: usize) -> impl Iterator<Item = &JsObject> {
        self.blocks[base / Self::BLOCK..]
            .iter()
            .flatten()
            .skip(base % Self::BLOCK)
    }

    pub(super) fn iter_mut_from(&mut self, base: usize) -> impl Iterator<Item = &mut JsObject> {
        self.blocks[base / Self::BLOCK..]
            .iter_mut()
            .flatten()
            .skip(base % Self::BLOCK)
    }
}

impl std::ops::Index<usize> for ObjectSlots {
    type Output = JsObject;

    fn index(&self, index: usize) -> &JsObject {
        &self.blocks[index / Self::BLOCK][index % Self::BLOCK]
    }
}

impl std::ops::IndexMut<usize> for ObjectSlots {
    fn index_mut(&mut self, index: usize) -> &mut JsObject {
        &mut self.blocks[index / Self::BLOCK][index % Self::BLOCK]
    }
}

#[cfg(test)]
mod tests {
    use super::{JsObject, ObjectSlots};
    use crate::value::RealmId;

    #[test]
    fn appending_and_restamping_a_realm_can_cross_block_boundaries() {
        let mut slots = ObjectSlots::default();
        let base = ObjectSlots::BLOCK - 1;
        let len = 2 * ObjectSlots::BLOCK + 1;
        for _ in 0..len {
            slots.push(JsObject::default());
        }
        for object in slots.iter_mut_from(base) {
            object.realm = RealmId(1);
        }
        assert_eq!(slots.len(), len);
        assert_eq!(slots[base - 1].realm, RealmId(0));
        assert_eq!(slots.iter_from(base).count(), len - base);
        assert!(slots.iter_from(base).all(|entry| entry.realm == RealmId(1)));
        assert_eq!(slots.iter_from(len).count(), 0);
        assert!(slots.get(len).is_none());
    }
}
