//! Named property storage. Static layouts own just the descriptors, small maps
//! carry insertion order in the existing slot sequence, and only a larger map
//! needs to associate an explicit ordinal with each name.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use super::{PropertyDescriptor, PropertyNameKey, is_canonical_index};
use crate::fast_hash::StringHasher;

type Entry = (PropertyNameKey, PropertyDescriptor);

/// The layout fixes the names and their order, never the attributes or values.
/// Each object retains its own mutable descriptors. Shape changes materialize a
/// normal map before the first addition or deletion.
#[derive(Clone, Copy, Debug)]
pub(super) enum Layout {
    Array,
    Prototype,
    Arguments,
    Function,
    Method,
    Builtin,
}

impl Layout {
    fn keys(self) -> &'static [PropertyNameKey] {
        use PropertyNameKey::Static;
        match self {
            Self::Array => &[Static("length")],
            Self::Prototype => &[Static("constructor")],
            Self::Arguments => &[Static("length"), Static("callee")],
            Self::Function => &[Static("length"), Static("name"), Static("prototype")],
            Self::Method | Self::Builtin => &[Static("length"), Static("name")],
        }
    }
}

#[derive(Clone, Debug)]
struct Large {
    entries:
        HashMap<PropertyNameKey, (PropertyDescriptor, usize), BuildHasherDefault<StringHasher>>,
    next: usize,
}

impl Large {
    fn insert(&mut self, key: PropertyNameKey, value: PropertyDescriptor, ordered: bool) {
        let ordinal = if ordered {
            self.next += 1;
            self.next
        } else {
            0
        };
        self.entries.insert(key, (value, ordinal));
    }
}

#[derive(Clone, Debug)]
enum Storage {
    Fixed {
        layout: Layout,
        slots: Box<[PropertyDescriptor]>,
    },
    Small {
        entries: Vec<Entry>,
        /// One bit per entry, tracking non-index string keys in creation order.
        ordered: u16,
    },
    Large(Box<Large>),
}

#[derive(Clone, Debug)]
pub(crate) struct PropertyMap(Storage);

impl Default for PropertyMap {
    fn default() -> Self {
        Self(Storage::Small {
            entries: Vec::new(),
            ordered: 0,
        })
    }
}

impl PropertyMap {
    const SMALL_MAX: usize = 12;

    pub(super) fn fixed<const N: usize>(layout: Layout, slots: [PropertyDescriptor; N]) -> Self {
        debug_assert_eq!(layout.keys().len(), N);
        Self(Storage::Fixed {
            layout,
            slots: Box::new(slots),
        })
    }

    /// `CreateBuiltinFunction` creates length and then name before adding the
    /// function's remaining own properties. The realm bootstrap computes their
    /// descriptors after installing the intrinsic graph, so restore that actual
    /// initial order once; ordinary script definitions never call this helper.
    pub(super) fn finalize_builtin_callable_order(&mut self) {
        match &mut self.0 {
            Storage::Fixed { .. } => {} // callable fixed layouts already have the prefix
            Storage::Small { entries, ordered } => {
                let Some(length_index) =
                    entries.iter().position(|(key, _)| key.as_str() == "length")
                else {
                    return;
                };
                let Some(name_index) = entries.iter().position(|(key, _)| key.as_str() == "name")
                else {
                    return;
                };
                if length_index == 0 && name_index == 1 {
                    return;
                }
                let length = entries.remove(length_index);
                let name = entries.remove(name_index - usize::from(name_index > length_index));
                entries.insert(0, length);
                entries.insert(1, name);
                *ordered = entries.iter().enumerate().fold(0, |mask, (i, (key, _))| {
                    mask | if is_canonical_index(key.as_str()) {
                        0
                    } else {
                        1 << i
                    }
                });
            }
            Storage::Large(map) => {
                let Some((_, length)) = map.entries.get("length") else {
                    return;
                };
                let Some((_, name)) = map.entries.get("name") else {
                    return;
                };
                if *length == 1 && *name == 2 {
                    return;
                }
                for (_, ordinal) in map.entries.values_mut() {
                    if *ordinal != 0 {
                        *ordinal += 2;
                    }
                }
                map.entries.get_mut("length").expect("checked length").1 = 1;
                map.entries.get_mut("name").expect("checked name").1 = 2;
                map.next += 2;
            }
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&PropertyDescriptor> {
        match &self.0 {
            Storage::Fixed { layout, slots } => {
                let index = layout.keys().iter().position(|k| k.as_str() == key)?;
                slots.get(index)
            }
            Storage::Small { entries, .. } => entries
                .iter()
                .find(|(name, _)| name.as_str() == key)
                .map(|(_, value)| value),
            Storage::Large(map) => map.entries.get(key).map(|(value, _)| value),
        }
    }

    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut PropertyDescriptor> {
        match &mut self.0 {
            Storage::Fixed { layout, slots } => {
                let index = layout.keys().iter().position(|k| k.as_str() == key)?;
                slots.get_mut(index)
            }
            Storage::Small { entries, .. } => entries
                .iter_mut()
                .find(|(name, _)| name.as_str() == key)
                .map(|(_, value)| value),
            Storage::Large(map) => map.entries.get_mut(key).map(|(value, _)| value),
        }
    }

    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    fn materialize(&mut self, extra: usize) {
        if let Storage::Fixed { layout, slots } = &mut self.0 {
            let mut entries = Vec::with_capacity(slots.len() + extra);
            entries.extend(
                layout
                    .keys()
                    .iter()
                    .cloned()
                    .zip(std::mem::take(slots).into_vec()),
            );
            let ordered = (1 << entries.len()) - 1;
            self.0 = Storage::Small { entries, ordered };
        }
    }

    pub(crate) fn insert(&mut self, key: impl Into<PropertyNameKey>, value: PropertyDescriptor) {
        let key = key.into();
        let ordered = !is_canonical_index(key.as_str());
        self.set(key, value, ordered);
    }

    pub(super) fn define(&mut self, key: PropertyNameKey, value: PropertyDescriptor) {
        let ordered = !is_canonical_index(key.as_str());
        self.set(key, value, ordered);
    }

    fn set(&mut self, key: PropertyNameKey, value: PropertyDescriptor, track: bool) {
        if let Some(slot) = self.get_mut(key.as_str()) {
            *slot = value;
            return;
        }
        self.materialize(1);
        match &mut self.0 {
            Storage::Fixed { .. } => unreachable!(),
            Storage::Small { entries, ordered } if entries.len() < Self::SMALL_MAX => {
                if track {
                    *ordered |= 1 << entries.len();
                }
                // A Vec's default first allocation holds four descriptors, even
                // for an object which will never gain a second property.
                if entries.capacity() < 2 {
                    entries.reserve_exact(1);
                }
                entries.push((key, value));
            }
            Storage::Small { entries, ordered } => {
                let mut map = Large {
                    entries: HashMap::with_capacity_and_hasher(
                        entries.len() + 1,
                        BuildHasherDefault::default(),
                    ),
                    next: 0,
                };
                for (i, (name, descriptor)) in std::mem::take(entries).into_iter().enumerate() {
                    map.insert(name, descriptor, *ordered & (1 << i) != 0);
                }
                map.insert(key, value, track);
                self.0 = Storage::Large(Box::new(map));
            }
            Storage::Large(map) => map.insert(key, value, track),
        }
    }

    pub(crate) fn remove(&mut self, key: &str) -> Option<PropertyDescriptor> {
        if matches!(self.0, Storage::Fixed { .. }) && !self.contains_key(key) {
            return None;
        }
        self.materialize(0);
        match &mut self.0 {
            Storage::Fixed { .. } => unreachable!(),
            Storage::Small { entries, ordered } => {
                let index = entries.iter().position(|(name, _)| name.as_str() == key)?;
                let low = (1 << index) - 1;
                *ordered = (*ordered & low) | ((*ordered >> 1) & !low);
                Some(entries.remove(index).1)
            }
            Storage::Large(map) => map.entries.remove(key).map(|(descriptor, _)| descriptor),
        }
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &PropertyNameKey> {
        self.iter().map(|(key, _)| key)
    }

    pub(super) fn iter(&self) -> PropertyIter<'_> {
        match &self.0 {
            Storage::Fixed { layout, slots } => {
                PropertyIter::Fixed(layout.keys().iter().zip(slots.iter()))
            }
            Storage::Small { entries, .. } => PropertyIter::Small(entries.iter()),
            Storage::Large(map) => PropertyIter::Large(map.entries.iter()),
        }
    }

    /// Append string keys after integer indices. Large maps sort by ordinal
    /// instead of scanning a second key vector for every property.
    pub(super) fn append_named_keys(&self, names: &mut Vec<String>) {
        match &self.0 {
            Storage::Fixed { layout, .. } => {
                names.extend(layout.keys().iter().map(|key| key.as_str().to_owned()));
            }
            Storage::Small { entries, ordered } => {
                names.reserve(entries.len());
                for (i, (key, _)) in entries.iter().enumerate() {
                    if ordered & (1 << i) != 0 {
                        names.push(key.as_str().to_owned());
                    }
                }
                let untracked = names.len();
                for (i, (key, _)) in entries.iter().enumerate() {
                    if ordered & (1 << i) == 0 && !is_canonical_index(key.as_str()) {
                        names.push(key.as_str().to_owned());
                    }
                }
                names[untracked..].sort_unstable();
            }
            Storage::Large(map) => {
                let mut keys: Vec<_> = map
                    .entries
                    .iter()
                    .filter(|(key, _)| !is_canonical_index(key.as_str()))
                    .map(|(key, (_, ordinal))| (ordinal.wrapping_sub(1), key.as_str()))
                    .collect();
                keys.sort_unstable();
                names.extend(keys.into_iter().map(|(_, key)| key.to_owned()));
            }
        }
    }
}

impl<'a> IntoIterator for &'a PropertyMap {
    type Item = (&'a PropertyNameKey, &'a PropertyDescriptor);
    type IntoIter = PropertyIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub(crate) enum PropertyIter<'a> {
    Fixed(
        std::iter::Zip<
            std::slice::Iter<'static, PropertyNameKey>,
            std::slice::Iter<'a, PropertyDescriptor>,
        >,
    ),
    Small(std::slice::Iter<'a, Entry>),
    Large(std::collections::hash_map::Iter<'a, PropertyNameKey, (PropertyDescriptor, usize)>),
}

impl<'a> Iterator for PropertyIter<'a> {
    type Item = (&'a PropertyNameKey, &'a PropertyDescriptor);

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Fixed(slots) => slots.next(),
            Self::Small(entries) => entries.next().map(|(key, value)| (key, value)),
            Self::Large(entries) => entries.next().map(|(key, (value, _))| (key, value)),
        }
    }
}
