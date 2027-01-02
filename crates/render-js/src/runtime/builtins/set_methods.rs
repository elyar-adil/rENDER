//! The ES2025 Set methods (ECMA-262 24.2.4): `union`, `intersection`,
//! `difference`, `symmetricDifference`, `isSubsetOf`, `isSupersetOf` and
//! `isDisjointFrom`. Each takes a set-like `other`, which `GetSetRecord` reads
//! once: its `size`, `has` and `keys`, in that order.
//!
//! Live receiver walks use the same stable insertion serials as Set iterators.
//! The difference algorithm instead walks its initial independent result copy.
//! Callback-visible mutation and the identity of result intrinsics are preserved.

#![allow(
    clippy::cast_precision_loss,
    clippy::float_cmp,
    clippy::manual_let_else,
    clippy::too_many_lines
)]

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use crate::value::{CollectionKey, CollectionKind};
use render_dom::Dom;
use std::collections::HashMap;

/// A set-like argument, read once (ECMA-262 24.2.1.2 `GetSetRecord`).
struct SetRecord {
    object: ObjectId,
    size: f64,
    has: ObjectId,
    keys: ObjectId,
}

/// `-0` is stored as `+0`, as a Set's value is normalized (ECMA-262 24.2.4.1).
fn normalize_zero(value: JsValue) -> JsValue {
    if let JsValue::Number(number) = value
        && number == 0.0
    {
        return JsValue::Number(0.0);
    }
    value
}

/// An ordered, independently mutated result list. Removed positions are
/// tombstones and the derived `SameValueZero` index prevents quadratic scans.
#[derive(Default)]
struct SetResult {
    values: Vec<Option<JsValue>>,
    positions: HashMap<CollectionKey, usize>,
}

impl SetResult {
    fn insert(&mut self, value: JsValue) -> bool {
        let key = CollectionKey::from(&value);
        let std::collections::hash_map::Entry::Vacant(entry) = self.positions.entry(key) else {
            return false;
        };
        entry.insert(self.values.len());
        self.values.push(Some(value));
        true
    }

    fn remove(&mut self, value: &JsValue) {
        if let Some(position) = self.positions.remove(&CollectionKey::from(value)) {
            self.values[position] = None;
        }
    }

    fn into_values(self) -> Vec<JsValue> {
        self.values.into_iter().flatten().collect()
    }
}

impl JsRuntime {
    /// The Set the method was called on. Any other receiver, including a Map,
    /// is a `TypeError`.
    fn set_receiver(&self, receiver: ObjectId) -> Result<ObjectId, JsError> {
        match self.realm.host_ref(receiver) {
            Some(ObjectHost::Collection {
                kind: CollectionKind::Set,
                ..
            }) => Ok(receiver),
            _ => Err(JsError::type_error(
                "Set method called on an incompatible receiver",
            )),
        }
    }

    fn set_size(&self, set: ObjectId) -> usize {
        match self.realm.host_ref(set) {
            Some(ObjectHost::Collection { entries, .. }) => entries.len(),
            _ => 0,
        }
    }

    fn set_values(&self, set: ObjectId) -> Vec<JsValue> {
        match self.realm.host_ref(set) {
            Some(ObjectHost::Collection { entries, .. }) => {
                entries.iter().map(|(key, _)| key.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    fn set_has(&self, set: ObjectId, value: &JsValue) -> bool {
        self.branded_entry_index(set, CollectionKind::Set, value)
            .is_ok_and(|position| position.is_some())
    }

    /// `GetSetRecord`: the `size`, `has` and `keys` of a set-like, each checked as
    /// the spec requires before the next is read.
    fn get_set_record(&mut self, dom: &mut Dom, other: &JsValue) -> Result<SetRecord, JsError> {
        let JsValue::Object(object) = other else {
            return Err(JsError::type_error(
                "Set method argument must be a set-like object",
            ));
        };
        let object = *object;
        let raw_size = self.get_member(dom, object, "size")?;
        self.pin_value(&raw_size);
        let number = self.to_number_value(dom, &raw_size)?;
        if number.is_nan() {
            return Err(JsError::type_error("set-like size is not a number"));
        }
        let size = number.trunc();
        if size < 0.0 {
            return Err(self.range_error("set-like size is negative"));
        }
        let has = self.set_like_method(dom, object, "has")?;
        self.transient_roots.push(has);
        let keys = self.set_like_method(dom, object, "keys")?;
        self.transient_roots.push(keys);
        Ok(SetRecord {
            object,
            size,
            has,
            keys,
        })
    }

    fn set_like_method(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        name: &str,
    ) -> Result<ObjectId, JsError> {
        match self.get_member(dom, object, name)? {
            JsValue::Object(method) if Self::is_callable_object(method, &self.realm) => Ok(method),
            _ => Err(JsError::type_error(format!(
                "set-like {name} is not a function"
            ))),
        }
    }

    /// `GetKeysIterator`: call `other.keys()` and read the iterator's `next`.
    fn set_keys_iterator(
        &mut self,
        dom: &mut Dom,
        record: &SetRecord,
    ) -> Result<(ObjectId, ObjectId), JsError> {
        let iterator =
            self.call_with_this(dom, record.keys, &[], JsValue::Object(record.object))?;
        let JsValue::Object(iterator) = iterator else {
            return Err(JsError::type_error(
                "set-like keys() did not return an object",
            ));
        };
        self.transient_roots.push(iterator);
        let next = self.set_like_method(dom, iterator, "next")?;
        self.transient_roots.push(next);
        Ok((iterator, next))
    }

    /// Whether `other.has(value)` is true, through the record's own `has`.
    fn set_record_has(
        &mut self,
        dom: &mut Dom,
        record: &SetRecord,
        value: &JsValue,
    ) -> Result<bool, JsError> {
        Ok(self
            .call_with_this(
                dom,
                record.has,
                std::slice::from_ref(value),
                JsValue::Object(record.object),
            )?
            .is_truthy())
    }

    /// Copy the receiver's present contents and root each value across calls
    /// to user-defined Set-like methods.
    fn snapshot_set_result(&mut self, set: ObjectId) -> SetResult {
        let mut result = SetResult::default();
        for value in self.set_values(set) {
            self.pin_value(&value);
            result.insert(value);
        }
        result
    }

    fn insert_set_result(&mut self, result: &mut SetResult, value: JsValue) {
        let root = if let JsValue::Object(object) = &value {
            Some(*object)
        } else {
            None
        };
        if result.insert(value) {
            self.transient_roots.extend(root);
        }
    }

    /// Allocate with the actual intrinsic, not a replaceable global binding.
    fn create_set(&mut self, result: SetResult) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let prototype = self
            .realm
            .collection_intrinsic_prototype(CollectionKind::Set);
        let set = self.realm.collection(CollectionKind::Set, Some(prototype));
        if let Some(ObjectHost::Collection { entries, index, .. }) = self.realm.host_mut(set) {
            entries.extend(
                result
                    .into_values()
                    .into_iter()
                    .map(|value| (value.clone(), value)),
            );
            *index = crate::value::CollectionIndex::build(entries);
        }
        Ok(JsValue::Object(set))
    }

    /// Dispatches one of the seven Set methods on `receiver`.
    pub(in crate::runtime) fn dispatch_set_method(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let set = self.set_receiver(receiver)?;
        let other = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        let pinned = self.transient_roots.len();
        self.transient_roots.push(set);
        self.pin_value(&other);
        let result = match function {
            NativeFunction::CollectionUnion => self.set_union(dom, set, &other),
            NativeFunction::CollectionIntersection => self.set_intersection(dom, set, &other),
            NativeFunction::CollectionDifference => self.set_difference(dom, set, &other),
            NativeFunction::CollectionSymmetricDifference => {
                self.set_symmetric_difference(dom, set, &other)
            }
            NativeFunction::CollectionIsSubsetOf => self.set_is_subset_of(dom, set, &other),
            NativeFunction::CollectionIsSupersetOf => self.set_is_superset_of(dom, set, &other),
            NativeFunction::CollectionIsDisjointFrom => self.set_is_disjoint_from(dom, set, &other),
            _ => Err(JsError::type_error("not a Set method")),
        };
        self.transient_roots.truncate(pinned);
        result
    }

    /// ECMA-262 24.2.4.14 `Set.prototype.union`.
    fn set_union(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        let (iterator, next) = self.set_keys_iterator(dom, &record)?;
        let mut result = self.snapshot_set_result(set);
        while let Some(value) = self.iterator_next(dom, iterator, next)? {
            self.insert_set_result(&mut result, normalize_zero(value));
        }
        self.create_set(result)
    }

    /// ECMA-262 24.2.4.8 `Set.prototype.intersection`. It walks whichever of
    /// the two sides is smaller, so the `has` or `keys` calls are the fewest.
    fn set_intersection(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        let mut result = SetResult::default();
        if (self.set_size(set) as f64) <= record.size {
            self.prepare_collection_order(set, CollectionKind::Set)?;
            let mut cursor = 0;
            while let Some((value, _)) = self.next_ordered_entry(set, &mut cursor)? {
                let roots = self.transient_roots.len();
                self.pin_value(&value);
                let in_other = self.set_record_has(dom, &record, &value)?;
                self.transient_roots.truncate(roots);
                if in_other {
                    self.insert_set_result(&mut result, value);
                }
            }
        } else {
            let (iterator, next) = self.set_keys_iterator(dom, &record)?;
            while let Some(value) = self.iterator_next(dom, iterator, next)? {
                let value = normalize_zero(value);
                if self.set_has(set, &value) {
                    self.insert_set_result(&mut result, value);
                }
            }
        }
        self.create_set(result)
    }

    /// ECMA-262 24.2.4.5 `Set.prototype.difference`.
    fn set_difference(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        let mut result = self.snapshot_set_result(set);
        if (self.set_size(set) as f64) <= record.size {
            // The algorithm calls has on the original copy, not the receiver
            // as mutated by those calls.
            for position in 0..result.values.len() {
                if let Some(value) = result.values[position].clone()
                    && self.set_record_has(dom, &record, &value)?
                {
                    result.remove(&value);
                }
            }
        } else {
            let (iterator, next) = self.set_keys_iterator(dom, &record)?;
            while let Some(value) = self.iterator_next(dom, iterator, next)? {
                result.remove(&normalize_zero(value));
            }
        }
        self.create_set(result)
    }

    /// ECMA-262 24.2.4.12 `Set.prototype.symmetricDifference`.
    fn set_symmetric_difference(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        let (iterator, next) = self.set_keys_iterator(dom, &record)?;
        let mut result = self.snapshot_set_result(set);
        while let Some(value) = self.iterator_next(dom, iterator, next)? {
            let value = normalize_zero(value);
            if self.set_has(set, &value) {
                result.remove(&value);
            } else {
                self.insert_set_result(&mut result, value);
            }
        }
        self.create_set(result)
    }

    /// ECMA-262 24.2.4.9 `Set.prototype.isSubsetOf`.
    fn set_is_subset_of(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        if (self.set_size(set) as f64) > record.size {
            return Ok(JsValue::Boolean(false));
        }
        self.prepare_collection_order(set, CollectionKind::Set)?;
        let mut cursor = 0;
        while let Some((value, _)) = self.next_ordered_entry(set, &mut cursor)? {
            if !self.set_record_has(dom, &record, &value)? {
                return Ok(JsValue::Boolean(false));
            }
        }
        Ok(JsValue::Boolean(true))
    }

    /// ECMA-262 24.2.4.10 `Set.prototype.isSupersetOf`. Leaving early closes the
    /// keys iterator, as the spec's `IteratorClose` does.
    fn set_is_superset_of(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        if (self.set_size(set) as f64) < record.size {
            return Ok(JsValue::Boolean(false));
        }
        let (iterator, next) = self.set_keys_iterator(dom, &record)?;
        while let Some(value) = self.iterator_next(dom, iterator, next)? {
            if !self.set_has(set, &value) {
                self.close_iterator_object(dom, iterator)?;
                return Ok(JsValue::Boolean(false));
            }
        }
        Ok(JsValue::Boolean(true))
    }

    /// ECMA-262 24.2.4.11 `Set.prototype.isDisjointFrom`.
    fn set_is_disjoint_from(
        &mut self,
        dom: &mut Dom,
        set: ObjectId,
        other: &JsValue,
    ) -> Result<JsValue, JsError> {
        let record = self.get_set_record(dom, other)?;
        if (self.set_size(set) as f64) <= record.size {
            self.prepare_collection_order(set, CollectionKind::Set)?;
            let mut cursor = 0;
            while let Some((value, _)) = self.next_ordered_entry(set, &mut cursor)? {
                if self.set_record_has(dom, &record, &value)? {
                    return Ok(JsValue::Boolean(false));
                }
            }
        } else {
            let (iterator, next) = self.set_keys_iterator(dom, &record)?;
            while let Some(value) = self.iterator_next(dom, iterator, next)? {
                let value = normalize_zero(value);
                if self.set_has(set, &value) {
                    self.close_iterator_object(dom, iterator)?;
                    return Ok(JsValue::Boolean(false));
                }
            }
        }
        Ok(JsValue::Boolean(true))
    }
}
