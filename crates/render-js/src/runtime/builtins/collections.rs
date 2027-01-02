#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::float_cmp,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::needless_ifs,
    clippy::too_many_lines,
    clippy::wrong_self_convention
)]

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::object::PropertyName;
use crate::runtime::convert::required_argument;
use crate::runtime::convert::same_value_zero;
use crate::utf16::JsString;
use crate::value::CollectionKind;
use crate::value::NativeFunction;
use crate::value::ObjectHost;
use crate::value::{CollectionIndex, CollectionKey};
use crate::value::{CollectionOrder, CollectionView, IteratorSource, SourceIteratorKind};
use render_dom::Dom;
use std::collections::HashMap;

/// The entries of a collection, in insertion order.
type Entries = Vec<(JsValue, JsValue)>;

type CollectionStorageMut<'a> = (
    &'a mut Entries,
    &'a mut Option<Box<CollectionIndex>>,
    &'a mut Option<Box<CollectionOrder>>,
);

/// `GroupBy` preserves first occurrence order independently of its index.
type Groups = Vec<(JsValue, Vec<JsValue>)>;

#[derive(Clone, Copy)]
enum GroupKeyCoercion {
    Property,
    Zero,
}

/// The first argument, or `undefined` when the call has none.
fn first_argument(arguments: &[JsValue]) -> JsValue {
    arguments.first().cloned().unwrap_or(JsValue::Undefined)
}

/// `-0` as a key or a set member is stored as `+0` (ECMA-262 24.1.3.9 step 4,
/// 24.2.3.1 step 5 and 24.1.2.1 step 6.e).
fn normalize_zero(value: JsValue) -> JsValue {
    if let JsValue::Number(number) = value
        && number == 0.0
    {
        return JsValue::Number(0.0);
    }
    value
}

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_collections_native(
        &mut self,
        dom: &mut Dom,
        function: NativeFunction,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        match function {
            NativeFunction::SetAttribute => {
                let node = self.require_element(dom, receiver)?;
                let mut name = required_argument(arguments, 0, "setAttribute")?
                    .to_js_string()
                    .to_lossy();
                let value = required_argument(arguments, 1, "setAttribute")?.to_js_string();
                // Legacy DOM compatibility: a few older virtual-DOM builds
                // (including the Preact copy Bing serves to clients without
                // its homepage bundle) pass the IDL name `className` to
                // `setAttribute`. HTML attribute names are case-insensitive
                // and the standard stores that as `classname`, but every
                // browser-side intent behind this spelling is the class
                // attribute. Keep lower-case `classname` untouched.
                if name == "className"
                    && matches!(
                        dom.node(node).map(render_dom::Node::kind),
                        Some(render_dom::NodeKind::Element(element))
                            if element.namespace == render_dom::Namespace::Html
                    )
                {
                    name.clear();
                    name.push_str("class");
                }
                dom.set_attribute(node, name.clone(), value.to_lossy())?;
                if name.eq_ignore_ascii_case("onload")
                    && dom.attribute_ns(node, None, "onload")?.is_some()
                {
                    self.body_load_attribute_changed(dom, node, &name)?;
                }
                self.canvas_dimension_attribute_set(dom, node, &name);
                Ok(JsValue::Undefined)
            }
            NativeFunction::SetTimeout | NativeFunction::SetInterval => {
                self.register_timer(dom, function, arguments)
            }
            NativeFunction::CollectionGet(brand) => self.collection_get(receiver, brand, arguments),
            NativeFunction::CollectionSet(brand) => {
                let key = first_argument(arguments);
                let value = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
                self.collection_store(receiver, brand, key, value)?;
                Ok(JsValue::Object(receiver))
            }
            NativeFunction::CollectionGetOrInsert(brand) => {
                let key = first_argument(arguments);
                let value = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
                self.collection_get_or_insert(receiver, brand, key, value)
            }
            NativeFunction::CollectionGetOrInsertComputed(brand) => {
                let key = first_argument(arguments);
                let callback = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
                self.collection_get_or_insert_computed(dom, receiver, brand, key, &callback)
            }
            NativeFunction::CollectionAdd(brand) => {
                // A set member is its own value (ECMA-262 24.2.3.1 step 5).
                let value = normalize_zero(first_argument(arguments));
                self.collection_store(receiver, brand, value.clone(), value)?;
                Ok(JsValue::Object(receiver))
            }
            NativeFunction::CollectionHas(brand) => self.collection_has(receiver, brand, arguments),
            NativeFunction::CollectionDelete(brand) => {
                self.collection_delete(receiver, brand, arguments)
            }
            NativeFunction::CollectionClear(brand) => self.collection_clear(receiver, brand),
            NativeFunction::CollectionForEach(brand) => {
                self.collection_for_each(dom, receiver, brand, arguments)
            }
            NativeFunction::CollectionKeys(brand) => {
                self.collection_iterator(receiver, brand, CollectionView::Keys)
            }
            NativeFunction::CollectionValues(brand) => {
                self.collection_iterator(receiver, brand, CollectionView::Values)
            }
            NativeFunction::CollectionEntries(brand) => {
                self.collection_iterator(receiver, brand, CollectionView::Entries)
            }
            NativeFunction::CollectionSize(brand) => self.collection_size(receiver, brand),
            NativeFunction::CollectionSpecies => Ok(JsValue::Object(receiver)),
            NativeFunction::MapGroupBy => self.map_group_by(dom, arguments),
            NativeFunction::CollectionUnion
            | NativeFunction::CollectionIntersection
            | NativeFunction::CollectionDifference
            | NativeFunction::CollectionSymmetricDifference
            | NativeFunction::CollectionIsSubsetOf
            | NativeFunction::CollectionIsSupersetOf
            | NativeFunction::CollectionIsDisjointFrom => {
                self.dispatch_set_method(dom, function, receiver, arguments)
            }
            other => match self.dispatch_iterator_native(dom, other, receiver, arguments) {
                Some(result) => result,
                None => self.dispatch_string_native(dom, other, receiver, arguments),
            },
        }
    }
}

impl JsRuntime {
    /// `RequireInternalSlot` for a collection method (ECMA-262 24.1.3.1 and its
    /// counterparts): the receiver must be a collection of exactly `brand`. A
    /// proxy is not looked through.
    fn branded_entries(
        &self,
        receiver: ObjectId,
        brand: CollectionKind,
    ) -> Result<&Entries, JsError> {
        match self.realm.host_ref(receiver) {
            Some(ObjectHost::Collection { kind, entries, .. }) if *kind == brand => Ok(entries),
            _ => Err(JsError::type_error(format!(
                "method called on an incompatible receiver; expected a {brand:?}"
            ))),
        }
    }

    fn branded_entries_mut(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
    ) -> Result<CollectionStorageMut<'_>, JsError> {
        match self.realm.host_mut(receiver) {
            Some(ObjectHost::Collection {
                kind,
                entries,
                index,
                order,
            }) if *kind == brand => Ok((entries, index, order)),
            _ => Err(JsError::type_error(format!(
                "method called on an incompatible receiver; expected a {brand:?}"
            ))),
        }
    }

    pub(super) fn branded_entry_index(
        &self,
        receiver: ObjectId,
        brand: CollectionKind,
        key: &JsValue,
    ) -> Result<Option<usize>, JsError> {
        let entries = self.branded_entries(receiver, brand)?;
        if let Some(ObjectHost::Collection {
            index: Some(index), ..
        }) = self.realm.host_ref(receiver)
        {
            let position = index.positions.get(&CollectionKey::from(key)).copied();
            debug_assert!(position.is_none_or(|p| {
                entries
                    .get(p)
                    .is_some_and(|(candidate, _)| same_value_zero(candidate, key))
            }));
            return Ok(position);
        }
        Ok(entries
            .iter()
            .position(|(candidate, _)| same_value_zero(candidate, key)))
    }

    /// `CanBeHeldWeakly` (ECMA-262 9.13): an object, or a symbol that is not
    /// registered with `Symbol.for`.
    pub(in crate::runtime) fn can_be_held_weakly(&self, value: &JsValue) -> bool {
        match value {
            JsValue::Object(_) => true,
            JsValue::Symbol(symbol) => !self
                .global_symbol_registry
                .values()
                .any(|id| *id == symbol.id()),
            _ => false,
        }
    }

    pub(in crate::runtime) fn collection_constructor(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        kind: CollectionKind,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let prototype = self.new_target_intrinsic_prototype(dom, constructor, |realm| {
            realm.collection_intrinsic_prototype(kind)
        })?;
        self.with_transient_roots(&[prototype], |runtime| {
            runtime.ensure_heap_capacity(1)?;
            let collection = runtime.realm.collection(kind, Some(prototype));
            runtime.transient_roots.push(collection);
            let iterable = first_argument(arguments);
            if matches!(iterable, JsValue::Null | JsValue::Undefined) {
                return Ok(JsValue::Object(collection));
            }
            // ECMA-262 24.1.1.1: the observable adder lookup occurs on the
            // finished subclass instance, before the iterable is consumed.
            let adder_name = if kind.is_map() { "set" } else { "add" };
            let adder = match runtime.get_member(dom, collection, adder_name)? {
                JsValue::Object(adder) if Self::is_callable_object(adder, &runtime.realm) => adder,
                _ => {
                    return Err(JsError::type_error(format!(
                        "the collection's '{adder_name}' is not a function"
                    )));
                }
            };
            runtime.add_entries_from_iterable(dom, collection, kind, adder, &iterable)?;
            Ok(JsValue::Object(collection))
        })
    }

    /// `AddEntriesFromIterable` (ECMA-262 24.1.1.2): each item is handed to the
    /// adder, and an abrupt item closes the iterator.
    fn add_entries_from_iterable(
        &mut self,
        dom: &mut Dom,
        collection: ObjectId,
        kind: CollectionKind,
        adder: ObjectId,
        iterable: &JsValue,
    ) -> Result<(), JsError> {
        let pinned = self.transient_roots.len();
        self.transient_roots.extend([collection, adder]);
        let outcome = self.add_entries_steps(dom, collection, kind, adder, iterable);
        self.transient_roots.truncate(pinned);
        outcome
    }

    fn add_entries_steps(
        &mut self,
        dom: &mut Dom,
        collection: ObjectId,
        kind: CollectionKind,
        adder: ObjectId,
        iterable: &JsValue,
    ) -> Result<(), JsError> {
        let Some((iterator, next)) = self.get_iterator(dom, iterable)? else {
            return Err(JsError::type_error(format!(
                "{} is not iterable",
                iterable.to_js_string()
            )));
        };
        let pinned = self.transient_roots.len();
        self.transient_roots.extend([iterator, next]);
        let outcome = self.add_entries_stepping(dom, collection, kind, adder, iterator, next);
        self.transient_roots.truncate(pinned);
        outcome
    }

    fn add_entries_stepping(
        &mut self,
        dom: &mut Dom,
        collection: ObjectId,
        kind: CollectionKind,
        adder: ObjectId,
        iterator: ObjectId,
        next: ObjectId,
    ) -> Result<(), JsError> {
        while let Some(item) = self.iterator_next(dom, iterator, next)? {
            if let Err(error) = self.add_entry(dom, collection, kind, adder, item) {
                // IfAbruptCloseIterator (ECMA-262 7.4.6): the iterator closes and the
                // error from the entry is the one that propagates.
                return self.iterator_close(dom, iterator, Err(error));
            }
        }
        Ok(())
    }

    /// One step of `AddEntriesFromIterable`: a Map entry is read as `[key, value]`
    /// and passed to the adder as two arguments; a Set value is passed as is.
    fn add_entry(
        &mut self,
        dom: &mut Dom,
        collection: ObjectId,
        kind: CollectionKind,
        adder: ObjectId,
        item: JsValue,
    ) -> Result<(), JsError> {
        let arguments = if kind.is_map() {
            let JsValue::Object(entry) = item else {
                return Err(JsError::type_error("iterator value is not an entry object"));
            };
            let key = self.get_member(dom, entry, "0")?;
            let value = self.get_member(dom, entry, "1")?;
            vec![key, value]
        } else {
            vec![item]
        };
        self.call_with_this(dom, adder, &arguments, JsValue::Object(collection))?;
        Ok(())
    }

    /// `Map.groupBy(items, callbackfn)` (ECMA-262 24.1.2.1 `GroupBy` with the zero
    /// key coercion): a new `%Map%` maps each distinct key to the array of items
    /// it groups, with keys compared by `SameValueZero`.
    fn map_group_by(&mut self, dom: &mut Dom, arguments: &[JsValue]) -> Result<JsValue, JsError> {
        let items = first_argument(arguments);
        if matches!(items, JsValue::Undefined | JsValue::Null) {
            return Err(JsError::type_error(
                "Map.groupBy called on null or undefined",
            ));
        }
        let callback_value = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        let callback = Self::require_callable_object(&callback_value, &self.realm)?;
        let pinned = self.transient_roots.len();
        let outcome = self.build_group_by(dom, &items, callback);
        self.transient_roots.truncate(pinned);
        outcome
    }

    fn build_group_by(
        &mut self,
        dom: &mut Dom,
        items: &JsValue,
        callback: ObjectId,
    ) -> Result<JsValue, JsError> {
        let groups = self.group_items(dom, items, callback, GroupKeyCoercion::Zero)?;
        self.ensure_heap_capacity(1)?;
        let prototype = self.realm.map_prototype();
        let map = self.realm.collection(CollectionKind::Map, Some(prototype));
        self.transient_roots.push(map);
        for (key, values) in groups {
            let array = self.create_array_from_values(&values)?;
            self.collection_store(map, CollectionKind::Map, key, JsValue::Object(array))?;
        }
        Ok(JsValue::Object(map))
    }

    /// `Object.groupBy` uses the same iterator/callback algorithm as Map.groupBy
    /// but coerces keys via `ToPropertyKey` and builds a null-prototype object.
    pub(in crate::runtime) fn object_group_by(
        &mut self,
        dom: &mut Dom,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let items = first_argument(arguments);
        if matches!(items, JsValue::Undefined | JsValue::Null) {
            return Err(JsError::type_error(
                "Object.groupBy called on null or undefined",
            ));
        }
        let callback_value = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        let callback = Self::require_callable_object(&callback_value, &self.realm)?;
        let pinned = self.transient_roots.len();
        let result = (|| {
            let groups = self.group_items(dom, &items, callback, GroupKeyCoercion::Property)?;
            self.ensure_heap_capacity(1)?;
            let object = self.realm.create_object(None);
            self.transient_roots.push(object);
            for (key, values) in groups {
                // Keys have already undergone ToPropertyKey during iteration.
                let key = match key {
                    JsValue::Symbol(symbol) => PropertyName::Symbol(symbol),
                    JsValue::String(value) => PropertyName::String(value.to_key()),
                    _ => unreachable!("property-coerced group key"),
                };
                let array = self.create_array_from_values(&values)?;
                self.create_data_field_or_throw(dom, object, &key, JsValue::Object(array))?;
            }
            Ok(JsValue::Object(object))
        })();
        self.transient_roots.truncate(pinned);
        result
    }

    /// The shared `GroupBy` walk (ECMA-262 `GroupBy` and `AddValueToKeyedGroup`).
    /// Callback or key-coercion failure closes the real iterator, and
    /// retained values remain GC roots. A hash index keeps grouping linear
    /// even when every item has a different key.
    fn group_items(
        &mut self,
        dom: &mut Dom,
        items: &JsValue,
        callback: ObjectId,
        coercion: GroupKeyCoercion,
    ) -> Result<Groups, JsError> {
        let mut groups: Groups = Vec::new();
        let mut positions: HashMap<CollectionKey, usize> = HashMap::new();
        let Some((iterator, next)) = self.get_iterator(dom, items)? else {
            return Err(JsError::type_error(format!(
                "{} is not iterable",
                items.to_js_string()
            )));
        };
        self.transient_roots.extend([iterator, next]);
        let mut index = 0u64;
        loop {
            // GroupBy checks k < 2^53 - 1 before the next iterator step.
            if index >= 9_007_199_254_740_991 {
                return self.iterator_close(
                    dom,
                    iterator,
                    Err(JsError::type_error(
                        "groupBy index exceeds maximum safe integer",
                    )),
                );
            }
            let Some(value) = self.iterator_next(dom, iterator, next)? else {
                return Ok(groups);
            };
            self.pin_value(&value);
            let arguments = [value.clone(), JsValue::Number(index as f64)];
            let key = match self.call_with_this(dom, callback, &arguments, JsValue::Undefined) {
                Ok(key) => key,
                Err(error) => return self.iterator_close(dom, iterator, Err(error)),
            };
            let roots = self.transient_roots.len();
            self.pin_value(&key);
            let key = match coercion {
                GroupKeyCoercion::Zero => normalize_zero(key),
                GroupKeyCoercion::Property => match self.to_property_name(dom, &key) {
                    Ok(PropertyName::Symbol(symbol)) => JsValue::Symbol(symbol),
                    Ok(PropertyName::String(name)) => JsValue::String(JsString::from_key(&name)),
                    Err(error) => return self.iterator_close(dom, iterator, Err(error)),
                },
            };
            self.transient_roots.truncate(roots);
            let hash_key = CollectionKey::from(&key);
            if let Some(&position) = positions.get(&hash_key) {
                groups[position].1.push(value);
            } else {
                self.pin_value(&key);
                positions.insert(hash_key, groups.len());
                groups.push((key, vec![value]));
            }
            index += 1;
        }
    }

    pub(in crate::runtime) fn collection_get(
        &self,
        receiver: ObjectId,
        brand: CollectionKind,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let key = first_argument(arguments);
        Ok(self
            .branded_value(receiver, brand, &key)?
            .unwrap_or(JsValue::Undefined))
    }

    /// The store behind `set` and `add`: the brand is checked first, a weak
    /// collection takes only a value that `CanBeHeldWeakly`, and a `-0` key is
    /// stored as `+0`.
    pub(in crate::runtime) fn collection_store(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
        key: JsValue,
        value: JsValue,
    ) -> Result<(), JsError> {
        self.branded_entries(receiver, brand)?;
        if brand.is_weak() && !self.can_be_held_weakly(&key) {
            return Err(JsError::type_error(
                "invalid value used as a weak collection key",
            ));
        }
        let key = normalize_zero(key);
        let position = self.branded_entry_index(receiver, brand, &key)?;
        let (entries, index, order) = self.branded_entries_mut(receiver, brand)?;
        if let Some(position) = position {
            entries[position].1 = value;
        } else {
            if let Some(order) = order {
                order.append()?;
            }
            if let Some(index) = index {
                index
                    .positions
                    .insert(CollectionKey::from(&key), entries.len());
            }
            entries.push((key, value));
            if index.is_none() {
                *index = CollectionIndex::build(entries);
            }
        }
        Ok(())
    }

    /// The entry for `key` (already canonical) in a branded collection, if any.
    fn branded_value(
        &self,
        receiver: ObjectId,
        brand: CollectionKind,
        key: &JsValue,
    ) -> Result<Option<JsValue>, JsError> {
        let position = self.branded_entry_index(receiver, brand, key)?;
        let entries = self.branded_entries(receiver, brand)?;
        Ok(position.map(|position| entries[position].1.clone()))
    }

    /// `getOrInsert(key, value)` (upsert proposal, `Map` and `WeakMap`): the stored
    /// value for `key`, or `value` once it is stored for a key that was absent.
    fn collection_get_or_insert(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
        key: JsValue,
        value: JsValue,
    ) -> Result<JsValue, JsError> {
        self.branded_entries(receiver, brand)?;
        if brand.is_weak() && !self.can_be_held_weakly(&key) {
            return Err(JsError::type_error(
                "invalid value used as a weak collection key",
            ));
        }
        let key = normalize_zero(key);
        if let Some(existing) = self.branded_value(receiver, brand, &key)? {
            return Ok(existing);
        }
        self.collection_store(receiver, brand, key, value.clone())?;
        Ok(value)
    }

    /// `getOrInsertComputed(key, callbackfn)` (upsert proposal): the stored value for
    /// `key`, or the callback's result, which is stored unless the callback itself
    /// stored a value for `key`, in which case that entry is overwritten.
    fn collection_get_or_insert_computed(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        brand: CollectionKind,
        key: JsValue,
        callback: &JsValue,
    ) -> Result<JsValue, JsError> {
        self.branded_entries(receiver, brand)?;
        let callback = Self::require_callable_object(callback, &self.realm)?;
        if brand.is_weak() && !self.can_be_held_weakly(&key) {
            return Err(JsError::type_error(
                "invalid value used as a weak collection key",
            ));
        }
        let key = normalize_zero(key);
        if let Some(existing) = self.branded_value(receiver, brand, &key)? {
            return Ok(existing);
        }
        let value = self.call_with_this(
            dom,
            callback,
            std::slice::from_ref(&key),
            JsValue::Undefined,
        )?;
        self.collection_store(receiver, brand, key, value.clone())?;
        Ok(value)
    }

    pub(in crate::runtime) fn collection_has(
        &self,
        receiver: ObjectId,
        brand: CollectionKind,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let key = first_argument(arguments);
        Ok(JsValue::Boolean(
            self.branded_entry_index(receiver, brand, &key)?.is_some(),
        ))
    }

    pub(in crate::runtime) fn collection_delete(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let key = first_argument(arguments);
        let Some(position) = self.branded_entry_index(receiver, brand, &key)? else {
            return Ok(JsValue::Boolean(false));
        };
        let (entries, index, order) = self.branded_entries_mut(receiver, brand)?;
        entries.remove(position);
        if let Some(order) = order {
            order.remove(position);
        }
        if let Some(index) = index {
            index.positions.remove(&CollectionKey::from(&key));
            // Deleting a key shifts later entries in insertion order.
            for (position, (key, _)) in entries.iter().enumerate().skip(position) {
                index.positions.insert(CollectionKey::from(key), position);
            }
        }
        Ok(JsValue::Boolean(true))
    }

    pub(in crate::runtime) fn collection_clear(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
    ) -> Result<JsValue, JsError> {
        let (entries, index, order) = self.branded_entries_mut(receiver, brand)?;
        entries.clear();
        *index = None;
        if let Some(order) = order {
            order.clear();
        }
        Ok(JsValue::Undefined)
    }

    /// `get size` (ECMA-262 24.1.3.10 and 24.2.3.9): the entry count.
    pub(in crate::runtime) fn collection_size(
        &self,
        receiver: ObjectId,
        brand: CollectionKind,
    ) -> Result<JsValue, JsError> {
        let entries = self.branded_entries(receiver, brand)?;
        Ok(JsValue::Number(entries.len() as f64))
    }

    /// Only strong collections expose iteration. The derived serial order is
    /// initialized when needed, and a fresh cursor starts before every entry.
    pub(in crate::runtime) fn prepare_collection_order(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
    ) -> Result<(), JsError> {
        if brand.is_weak() {
            return Err(JsError::type_error("weak collections are not iterable"));
        }
        let (entries, _, order) = self.branded_entries_mut(receiver, brand)?;
        order.get_or_insert_with(|| Box::new(CollectionOrder::new(entries.len())));
        Ok(())
    }

    /// Read the next currently-live entry in insertion order, without a
    /// snapshot and without holding a borrow across JavaScript callbacks.
    pub(in crate::runtime) fn next_ordered_entry(
        &self,
        receiver: ObjectId,
        cursor: &mut usize,
    ) -> Result<Option<(JsValue, JsValue)>, JsError> {
        let Some(ObjectHost::Collection {
            entries,
            order: Some(order),
            ..
        }) = self.realm.host_ref(receiver)
        else {
            return Err(JsError::type_error(
                "invalid live collection iterator target",
            ));
        };
        let Some((position, next)) = order.next_at(*cursor) else {
            return Ok(None);
        };
        *cursor = next;
        let entry = entries
            .get(position)
            .expect("collection order and entries agree");
        Ok(Some(entry.clone()))
    }

    pub(in crate::runtime) fn collection_for_each(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        brand: CollectionKind,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        self.branded_entries(receiver, brand)?;
        let callback_value = first_argument(arguments);
        let callback = Self::require_callable_object(&callback_value, &self.realm)?;
        let this_argument = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        self.prepare_collection_order(receiver, brand)?;
        let pinned = self.transient_roots.len();
        self.transient_roots.extend([receiver, callback]);
        self.pin_value(&this_argument);
        let outcome = (|| {
            let mut cursor = 0;
            while let Some((key, value)) = self.next_ordered_entry(receiver, &mut cursor)? {
                let callback_arguments = if brand.is_map() {
                    [value, key, JsValue::Object(receiver)]
                } else {
                    [key.clone(), key, JsValue::Object(receiver)]
                };
                self.call_with_this(dom, callback, &callback_arguments, this_argument.clone())?;
            }
            Ok(JsValue::Undefined)
        })();
        self.transient_roots.truncate(pinned);
        outcome
    }

    pub(in crate::runtime) fn collection_iterator(
        &mut self,
        receiver: ObjectId,
        brand: CollectionKind,
        view: CollectionView,
    ) -> Result<JsValue, JsError> {
        self.prepare_collection_order(receiver, brand)?;
        self.with_transient_roots(&[receiver], |runtime| runtime.ensure_heap_capacity(1))?;
        let kind = if brand.is_map() {
            SourceIteratorKind::Map
        } else {
            SourceIteratorKind::Set
        };
        Ok(JsValue::Object(self.realm.source_iterator(
            kind,
            IteratorSource::LiveCollection {
                target: Some(receiver),
                view,
            },
        )))
    }

    /// Step the intrinsic source, shared by direct `next()` and the optimized
    /// internal iterator protocol (which skips the unobservable result object).
    pub(in crate::runtime) fn advance_collection_iterator(
        &mut self,
        receiver: ObjectId,
    ) -> Result<Option<JsValue>, JsError> {
        let live = match self.realm.host_ref(receiver) {
            Some(ObjectHost::CollectionIterator {
                kind,
                source: IteratorSource::LiveCollection { target, view },
                index,
            }) => Some((*kind, *target, *view, *index)),
            _ => None,
        };
        if let Some((kind, target, view, mut cursor)) = live {
            let Some(target) = target else {
                return Ok(None);
            };
            let entry = self.next_ordered_entry(target, &mut cursor)?;
            let Some(ObjectHost::CollectionIterator {
                source: IteratorSource::LiveCollection { target: stored, .. },
                index,
                ..
            }) = self.realm.host_mut(receiver)
            else {
                return Err(JsError::type_error(
                    "incompatible collection iterator receiver",
                ));
            };
            *index = cursor;
            // Once an iterator reports done, later insertions are invisible.
            if entry.is_none() {
                *stored = None;
            }
            let Some((key, value)) = entry else {
                return Ok(None);
            };
            let item = match view {
                CollectionView::Keys => key,
                CollectionView::Values if kind == SourceIteratorKind::Map => value,
                CollectionView::Values => key,
                CollectionView::Entries => {
                    let values = if kind == SourceIteratorKind::Map {
                        [key, value]
                    } else {
                        [key.clone(), key]
                    };
                    JsValue::Object(self.with_transient_roots(&[receiver, target], |runtime| {
                        runtime.create_array_from_values(&values)
                    })?)
                }
            };
            return Ok(Some(item));
        }
        let Some(ObjectHost::CollectionIterator { source, index, .. }) =
            self.realm.host_mut(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible collection iterator receiver",
            ));
        };
        Ok(source.advance(index))
    }

    pub(in crate::runtime) fn collection_iterator_next(
        &mut self,
        receiver: ObjectId,
        kind: SourceIteratorKind,
    ) -> Result<JsValue, JsError> {
        let Some(ObjectHost::CollectionIterator {
            kind: actual_kind, ..
        }) = self.realm.host_ref(receiver)
        else {
            return Err(JsError::type_error(
                "incompatible collection iterator receiver",
            ));
        };
        if *actual_kind != kind {
            return Err(JsError::type_error("incompatible iterator receiver"));
        }
        let value = self.advance_collection_iterator(receiver)?;
        // The value may be a newly allocated entry pair, not yet reachable
        // from the collection. Keep it live while allocating the result.
        let pinned = self.transient_roots.len();
        if let Some(value) = &value {
            self.pin_value(value);
        }
        let result = (|| {
            self.ensure_heap_capacity(1)?;
            let result = self.realm.create_ordinary_object();
            self.realm
                .set_property(result, "done".to_owned(), JsValue::Boolean(value.is_none()));
            self.realm.set_property(
                result,
                "value".to_owned(),
                value.unwrap_or(JsValue::Undefined),
            );
            Ok(JsValue::Object(result))
        })();
        self.transient_roots.truncate(pinned);
        result
    }
}
