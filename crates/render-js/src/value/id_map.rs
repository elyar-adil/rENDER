//! Rare property sets keyed by a symbol or private name. A single symbol
//! (notably `arguments[Symbol.iterator]`) needs just one slot. Allocate the
//! first tree node only when a second distinct name arrives.

use std::collections::BTreeMap;

#[derive(Clone, Debug)]
enum Entries<T> {
    One(u64, T),
    Many(BTreeMap<u64, T>),
}

#[derive(Clone, Debug)]
pub(super) struct IdMap<T>(Option<Box<Entries<T>>>);

impl<T> Default for IdMap<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> IdMap<T> {
    pub(super) fn get(&self, key: u64) -> Option<&T> {
        match self.0.as_deref()? {
            Entries::One(id, value) => (*id == key).then_some(value),
            Entries::Many(map) => map.get(&key),
        }
    }

    pub(super) fn insert(&mut self, key: u64, value: T) {
        match self.0.as_deref_mut() {
            None => self.0 = Some(Box::new(Entries::One(key, value))),
            Some(Entries::Many(map)) => {
                map.insert(key, value);
            }
            Some(Entries::One(id, old)) if *id == key => *old = value,
            Some(one @ Entries::One(..)) => {
                let Entries::One(id, old) = std::mem::replace(one, Entries::Many(BTreeMap::new()))
                else {
                    unreachable!();
                };
                *one = Entries::Many(BTreeMap::from([(id, old), (key, value)]));
            }
        }
    }

    pub(super) fn remove(&mut self, key: u64) {
        match self.0.as_deref_mut() {
            Some(Entries::One(id, _)) if *id == key => self.0 = None,
            Some(Entries::Many(map)) => {
                map.remove(&key);
                if map.len() == 1
                    && let Some((id, value)) = map.pop_first()
                {
                    self.0 = Some(Box::new(Entries::One(id, value)));
                }
            }
            _ => {}
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&u64, &T)> {
        let (one, many) = match self.0.as_deref() {
            None => (None, None),
            Some(Entries::One(id, value)) => (Some((id, value)), None),
            Some(Entries::Many(map)) => (None, Some(map)),
        };
        one.into_iter().chain(many.into_iter().flatten())
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &T> {
        self.iter().map(|(_, value)| value)
    }

    /// Visit the common empty and singleton cases without building iterators
    /// for the collector.
    pub(super) fn visit(&self, mut f: impl FnMut(&T)) {
        match self.0.as_deref() {
            None => {}
            Some(Entries::One(_, value)) => f(value),
            Some(Entries::Many(map)) => map.values().for_each(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::IdMap;

    #[test]
    fn replacement_and_deletion_keep_every_live_id_across_tree_transitions() {
        let mut map = IdMap::default();
        assert_eq!(map.get(9), None);
        map.insert(9, "old");
        map.insert(9, "new");
        map.remove(3);
        assert_eq!(map.get(9), Some(&"new"));
        map.insert(3, "earlier");
        map.insert(5, "middle");
        assert_eq!(
            map.values().copied().collect::<Vec<_>>(),
            ["earlier", "middle", "new"]
        );
        map.remove(5);
        map.remove(9);
        assert_eq!(map.get(3), Some(&"earlier"));
        map.remove(3);
        assert!(map.iter().next().is_none());
    }
}
