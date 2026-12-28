//! `structuredClone` (HTML structured serialize).
//!
//! Frameworks use it to hand state to a worker or to snapshot it, so a missing
//! global is a `ReferenceError` at the point of use. This implements the
//! minimum honest version of the structured serialize algorithm: a deep copy
//! that preserves graph shape, so a cycle in the input is a cycle in the
//! output rather than a stack overflow.
//!
//! **What is covered.** Primitives (including `undefined` and `NaN`), plain
//! objects, arrays, `Map`, `Set`, `Date`, `RegExp`, every typed-array kind, and
//! `ArrayBuffer`, `DataView`, and ordinary `ArrayBuffer` transfer lists. Cycles
//! and repeated references are preserved, because the
//! algorithm memoises by source object rather than walking the graph
//! repeatedly.
//!
//! **What throws, and why that is the point.** A function, a symbol, a promise,
//! and every other host the algorithm lists as non-cloneable raise a
//! `DataCloneError`. Silently dropping them is the failure mode to avoid: code
//! that clones state containing a callback would otherwise get back an object
//! quietly missing that callback, and fail later and further away. A symbol
//! *key* is different: the algorithm copies own enumerable **string**-keyed
//! properties, so a symbol-keyed property is skipped without error, exactly as
//! a browser does.
//!
//! **Known limits, stated rather than hidden.** Transferable `MessagePort`s and
//! shared-memory clone identity are not supported. A DOM node, a `Blob`, a
//! `Storage` area and the other host objects are not cloneable here and throw,
//! which is also what the real algorithm does for a node the embedder cannot
//! transfer. The thrown value is a real `DOMException` named
//! `"DataCloneError"` carrying the legacy `code` 25, so `e instanceof
//! DOMException`, `e.name` and `e.code` all answer - and `e instanceof Error` is
//! true too, because `WebIDL` §3.14.1 hangs `DOMException.prototype` off
//! `%Error.prototype%`.

use std::collections::BTreeMap;

use crate::JsError;
use crate::JsValue;
use crate::ObjectId;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::dom_exception::DomExceptionName;
use crate::utf16::JsString;
use crate::value::{NativeFunction, ObjectHost, TypedArrayKind, TypedBuffer};
use render_dom::Dom;

/// Source object to its copy, which is what makes cycles terminate and repeated
/// references stay shared.
type Memo = BTreeMap<ObjectId, ObjectId>;

/// `ArrayBuffer` source objects whose bytes are transferred, not copied, and the
/// buffer that takes those bytes in the clone.
pub(in crate::runtime) type TransferMap = BTreeMap<ObjectId, TypedBuffer>;

impl JsRuntime {
    pub(in crate::runtime) fn dispatch_structured_clone_native(
        &mut self,
        dom: &mut Dom,
        _function: NativeFunction,
        _receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let value = crate::runtime::convert::required_argument(arguments, 0, "structuredClone")?;
        let transfer = match arguments.get(1) {
            Some(JsValue::Object(options)) => self.get_member(dom, *options, "transfer")?,
            None | Some(JsValue::Undefined | JsValue::Null) => JsValue::Undefined,
            Some(_) => {
                return Err(JsError::type_error(
                    "structuredClone options must be an object",
                ));
            }
        };
        if matches!(transfer, JsValue::Undefined) {
            return self.structured_clone_value(value, &mut Memo::new());
        }
        self.clone_with_array_buffer_transfers(dom, value, &transfer)
    }

    /// The `WebIDL` transfer sequence is converted before buffer validation.
    /// Pin each yielded object and the iterator across accessor/user-code calls;
    /// detach only after every entry and the complete clone have succeeded.
    fn clone_with_array_buffer_transfers(
        &mut self,
        dom: &mut Dom,
        value: &JsValue,
        transfer: &JsValue,
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(list) = transfer else {
            return Err(JsError::type_error("transfer must be an iterable object"));
        };
        let mark = self.transient_roots.len();
        self.transient_roots.push(*list);
        if let JsValue::Object(id) = value {
            self.transient_roots.push(*id);
        }
        let result = (|| {
            let Some((iterator, next)) = self.get_iterator(dom, transfer)? else {
                return Err(JsError::type_error("transfer must be iterable"));
            };
            self.transient_roots.extend([iterator, next]);
            let mut objects = Vec::new();
            while let Some(item) = self.iterator_next(dom, iterator, next)? {
                let JsValue::Object(object) = item else {
                    return Err(JsError::type_error("transfer entries must be objects"));
                };
                if objects.len() >= super::array::MAX_MATERIALIZED_ELEMENTS {
                    return Err(JsError::resource(
                        "transfer sequence exceeds the materialization bound",
                    ));
                }
                self.transient_roots.push(object);
                objects.push(object);
            }
            let mut moved = TransferMap::new();
            let mut sources = Vec::new();
            for object in objects {
                self.prepare_array_buffer_transfer(object, &mut moved, &mut sources)?;
            }
            let result =
                self.structured_clone_value_with_transfers(value, &mut Memo::new(), Some(&moved))?;
            if sources.iter().any(TypedBuffer::is_detached) {
                return Err(self.dom_exception(
                    DomExceptionName::DataClone,
                    "ArrayBuffer was detached during serialization",
                ));
            }
            for source in sources {
                source.detach();
            }
            Ok(result)
        })();
        self.transient_roots.truncate(mark);
        result
    }

    pub(in crate::runtime) fn prepare_array_buffer_transfer(
        &mut self,
        object: ObjectId,
        moved: &mut TransferMap,
        sources: &mut Vec<TypedBuffer>,
    ) -> Result<(), JsError> {
        let Some(ObjectHost::ArrayBufferHost(buffer)) = self.realm.host(object) else {
            return Err(self.data_clone_error(&JsValue::Object(object)));
        };
        if buffer.is_detached() || buffer.is_immutable() || buffer.is_shared() {
            return Err(self.dom_exception(
                DomExceptionName::DataClone,
                "ArrayBuffer is not transferable",
            ));
        }
        if moved.contains_key(&object) {
            return Err(self.dom_exception(
                DomExceptionName::DataClone,
                "ArrayBuffer appears twice in the transfer list",
            ));
        }
        moved.insert(object, copy_buffer(&buffer));
        sources.push(buffer);
        Ok(())
    }

    pub(in crate::runtime) fn structured_clone_value(
        &mut self,
        value: &JsValue,
        memo: &mut Memo,
    ) -> Result<JsValue, JsError> {
        self.structured_clone_value_with_transfers(value, memo, None)
    }

    /// Structured serialize with an optional transfer list. A source buffer in
    /// `transfers` is not copied: the clone gets the already-moved bytes, and
    /// the caller detaches the source after the whole clone succeeds.
    pub(in crate::runtime) fn structured_clone_value_with_transfers(
        &mut self,
        value: &JsValue,
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<JsValue, JsError> {
        // The memo and intermediate clones live in Rust frames rather than the
        // JS heap. Retain the source and the new graph until serialization
        // completes; cloning a RegExp now participates in object collection.
        let mark = self.transient_roots.len();
        if let JsValue::Object(object) = value {
            self.transient_roots.push(*object);
        }
        let result = self.clone_value_pinned(value, memo, transfers);
        self.transient_roots.truncate(mark);
        result
    }

    fn clone_value_pinned(
        &mut self,
        value: &JsValue,
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<JsValue, JsError> {
        let result = self.clone_value_inner(value, memo, transfers);
        if let Ok(JsValue::Object(copy)) = &result {
            if let JsValue::Object(source) = value {
                memo.insert(*source, *copy);
            }
            self.transient_roots.push(*copy);
        }
        result
    }

    fn clone_value_inner(
        &mut self,
        value: &JsValue,
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<JsValue, JsError> {
        // Every primitive is transferred by value. A symbol is the one
        // exception: it is not serializable, so it is a `DataCloneError`.
        let object = match value {
            JsValue::Symbol(_) => return Err(self.data_clone_error(value)),
            JsValue::Object(object) => *object,
            other => return Ok(other.clone()),
        };
        if let Some(copied) = memo.get(&object) {
            return Ok(JsValue::Object(*copied));
        }
        if let Some(buffer) = transfers.and_then(|transfers| transfers.get(&object)) {
            return Ok(JsValue::Object(self.array_buffer_object(buffer)?));
        }
        match self.realm.host(object) {
            // `Ordinary` is the default host, so it is what a plain object, an
            // object literal, and a prototype-less object all carry. It is the
            // only host with no internal slots of its own, which is exactly the
            // algorithm's "ordinary object" case.
            Some(ObjectHost::Ordinary) => self.clone_plain_object(object, memo, transfers),
            Some(ObjectHost::Array) => self.clone_array(object, memo, transfers),
            Some(ObjectHost::DateInstance(ms)) => self.clone_date(ms),
            Some(ObjectHost::RegExp(index)) => {
                let Some(compiled) = self.regexes.get(index) else {
                    return Err(self.data_clone_error(value));
                };
                let source = compiled.compiled.source();
                let flags = compiled.compiled.flags().describe().clone();
                self.clone_regexp(&source, &flags)
            }
            Some(ObjectHost::Collection { kind, entries, .. }) => {
                // A weak collection is not in the algorithm's serializable set,
                // and its entries are not observable, so it throws rather than
                // cloning as an empty strong collection.
                if kind.is_weak() {
                    return Err(self.data_clone_error(value));
                }
                self.clone_collection(kind, &entries, memo, transfers)
            }
            Some(ObjectHost::TypedArray {
                kind,
                buffer,
                start,
                length,
            }) => {
                if buffer
                    .view_length(kind.element_size(), start, length)
                    .is_none()
                {
                    return Err(self.data_clone_error(value));
                }
                let copy = self.clone_buffer_for_view(&buffer, memo, transfers)?;
                let prototype = self.typed_array_prototype(kind);
                self.ensure_heap_capacity(1)?;
                Ok(JsValue::Object(
                    self.realm.typed_array(kind, copy, start, length, prototype),
                ))
            }
            Some(ObjectHost::DataView {
                buffer,
                byte_offset,
                byte_length,
            }) => {
                if buffer.view_length(1, byte_offset, byte_length).is_none() {
                    return Err(self.data_clone_error(value));
                }
                let copied = self.clone_buffer_for_view(&buffer, memo, transfers)?;
                let prototype = self
                    .realm
                    .global("DataView")
                    .and_then(|constructor| match constructor {
                        JsValue::Object(id) => self.realm.get_property(id, "prototype"),
                        _ => None,
                    })
                    .and_then(|value| match value {
                        JsValue::Object(id) => Some(id),
                        _ => None,
                    });
                self.ensure_heap_capacity(1)?;
                let object = self.realm.create_object(prototype);
                *self.realm.host_mut(object).expect("new DataView") = ObjectHost::DataView {
                    buffer: copied,
                    byte_offset,
                    byte_length,
                };
                Ok(JsValue::Object(object))
            }
            Some(ObjectHost::ArrayBufferHost(buffer)) => {
                if buffer.is_detached() || buffer.is_shared() {
                    return Err(self.data_clone_error(value));
                }
                Ok(JsValue::Object(
                    self.array_buffer_object(&copy_buffer(&buffer))?,
                ))
            }
            // A callable, a promise, a weak collection, a proxy, and every
            // other host the algorithm lists as non-cloneable.
            Some(_) => Err(self.data_clone_error(value)),
            // No host at all: a boxed primitive such as `Object(1)`, which the
            // algorithm does not serialize, so it is refused.
            None => Err(self.data_clone_error(value)),
        }
    }

    /// Copy an array's own indexed elements, keeping holes as holes and
    /// preserving a repeated reference to the same element object.
    fn clone_array(
        &mut self,
        object: ObjectId,
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<JsValue, JsError> {
        let length = self
            .realm
            .get_property(object, "length")
            .map(|value| crate::runtime::builtins::array::to_length(&value))
            .transpose()?
            .unwrap_or(0.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "to_length is a non-negative integer bounded by the array limit"
        )]
        let length = length as usize;
        self.ensure_heap_capacity(1)?;
        let copy = self.realm.create_array();
        // Register before recursing so a self-referential array terminates.
        memo.insert(object, copy);
        self.transient_roots.push(copy);
        for index in 0..length {
            let key = index.to_string();
            let Some(descriptor) = self.realm.own_property(object, &key) else {
                continue;
            };
            let value = self.clone_value_pinned(&descriptor.value, memo, transfers)?;
            self.realm.set_property(copy, key, value);
        }
        self.realm
            .set_property(copy, "length".to_owned(), JsValue::Number(length as f64));
        Ok(JsValue::Object(copy))
    }

    /// Copy an ordinary object's own enumerable **string**-keyed properties. A
    /// symbol key is skipped without error, which is what the algorithm's
    /// "enumerable own properties" step does.
    fn clone_plain_object(
        &mut self,
        object: ObjectId,
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<JsValue, JsError> {
        self.ensure_heap_capacity(1)?;
        let copy = self.realm.create_ordinary_object();
        memo.insert(object, copy);
        self.transient_roots.push(copy);
        let properties = self
            .realm
            .enumerable_own_properties(object)
            .unwrap_or_default();
        for (key, value) in properties {
            let cloned = self.clone_value_pinned(&value, memo, transfers)?;
            self.realm.set_property(copy, key, cloned);
        }
        Ok(JsValue::Object(copy))
    }

    fn clone_date(&mut self, ms: f64) -> Result<JsValue, JsError> {
        let prototype = self.date_prototype();
        self.ensure_heap_capacity(1)?;
        let object = self.realm.create_object(prototype);
        if let Some(host) = self.realm.host_mut(object) {
            *host = ObjectHost::DateInstance(ms);
        }
        Ok(JsValue::Object(object))
    }

    fn clone_regexp(&mut self, source: &JsString, flags: &str) -> Result<JsValue, JsError> {
        let object = self.construct_regex(source, flags)?;
        Ok(JsValue::Object(object))
    }

    /// Copy a `Map` or a `Set`. A `Map`'s keys are cloned as well as its
    /// values, so a key that is itself an object is a distinct copy.
    fn clone_collection(
        &mut self,
        kind: crate::value::CollectionKind,
        entries: &[(JsValue, JsValue)],
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<JsValue, JsError> {
        let mut cloned = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            cloned.push((
                self.clone_value_pinned(key, memo, transfers)?,
                self.clone_value_pinned(value, memo, transfers)?,
            ));
        }
        let prototype = self.collection_prototype(kind);
        self.ensure_heap_capacity(1)?;
        let object = self.realm.create_object(prototype);
        if let Some(host) = self.realm.host_mut(object) {
            *host = ObjectHost::Collection {
                kind,
                index: crate::value::CollectionIndex::build(&cloned),
                entries: cloned,
            };
        }
        Ok(JsValue::Object(object))
    }

    /// A view serializes its entire backing buffer, not just its visible
    /// slice. The same serialized buffer must back every cloned alias/view.
    fn clone_buffer_for_view(
        &mut self,
        buffer: &TypedBuffer,
        memo: &mut Memo,
        transfers: Option<&TransferMap>,
    ) -> Result<TypedBuffer, JsError> {
        let source = self.array_buffer_object(buffer)?;
        let cloned = self.clone_value_pinned(&JsValue::Object(source), memo, transfers)?;
        let JsValue::Object(object) = cloned else {
            unreachable!("buffer clone is an object");
        };
        let Some(ObjectHost::ArrayBufferHost(copied)) = self.realm.host(object) else {
            unreachable!("cloned buffer host");
        };
        Ok(copied)
    }

    fn typed_array_prototype(&self, kind: TypedArrayKind) -> Option<ObjectId> {
        self.realm
            .global(kind.name())
            .and_then(|value| match value {
                JsValue::Object(constructor) => self.realm.get_property(constructor, "prototype"),
                _ => None,
            })
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            })
    }

    fn date_prototype(&self) -> Option<ObjectId> {
        self.realm
            .global("Date")
            .and_then(|value| match value {
                JsValue::Object(constructor) => self.realm.get_property(constructor, "prototype"),
                _ => None,
            })
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            })
    }

    fn collection_prototype(&self, kind: crate::value::CollectionKind) -> Option<ObjectId> {
        let name = match kind {
            crate::value::CollectionKind::Map => "Map",
            crate::value::CollectionKind::Set => "Set",
            crate::value::CollectionKind::WeakMap => "WeakMap",
            crate::value::CollectionKind::WeakSet => "WeakSet",
        };
        self.realm
            .global(name)
            .and_then(|value| match value {
                JsValue::Object(constructor) => self.realm.get_property(constructor, "prototype"),
                _ => None,
            })
            .and_then(|value| match value {
                JsValue::Object(object) => Some(object),
                _ => None,
            })
    }

    /// The algorithm's `DataCloneError`, as the interface a script can name.
    ///
    /// The HTML Structured Cloning Algorithm says "throw a `DataCloneError`
    /// `DOMException`", and that is now a real `DOMException` rather than a
    /// renamed `TypeError`: `e instanceof DOMException` is true, `e.code` is
    /// 25, and `e.name` is still `"DataCloneError"`, so the two idioms that were
    /// previously mutually exclusive both work. `e instanceof Error` was true
    /// before and stays true, because `WebIDL` §3.14.1 hangs
    /// `DOMException.prototype` off `%Error.prototype%`.
    fn data_clone_error(&mut self, value: &JsValue) -> JsError {
        let description = match value {
            JsValue::Symbol(symbol) => symbol.to_display().to_lossy(),
            JsValue::Object(_) => "[object Object]".to_owned(),
            other => other.to_js_string().to_lossy(),
        };
        self.dom_exception(
            DomExceptionName::DataClone,
            format!("{description} could not be cloned."),
        )
    }
}

fn copy_buffer(buffer: &TypedBuffer) -> TypedBuffer {
    let bytes = buffer.bytes();
    if buffer.is_immutable() {
        TypedBuffer::new_immutable(bytes)
    } else if let Some(maximum) = buffer.max_byte_length() {
        TypedBuffer::new_resizable(bytes, maximum)
    } else {
        TypedBuffer::new(bytes)
    }
}

#[cfg(test)]
mod tests {
    use crate::runtime::JsRuntime;
    use render_html::parse_document;

    /// Every expectation in this module was measured against Node v24.13.1
    /// running the same expression, so a divergence is an engine change rather
    /// than a hand-computed guess.
    fn run(source: &str) -> String {
        let mut parsed = parse_document("<!doctype html><p></p>");
        let mut runtime = JsRuntime::new(&parsed.dom);
        let outcome = runtime
            .execute(&mut parsed.dom, source)
            .expect("clone probe executes");
        outcome.value.to_js_string().to_lossy()
    }

    #[test]
    fn a_plain_object_and_an_array_are_copied_deeply() {
        assert_eq!(
            run("JSON.stringify(structuredClone({a: 1, b: {c: 2}}))"),
            "{\"a\":1,\"b\":{\"c\":2}}"
        );
        assert_eq!(
            run("JSON.stringify(structuredClone([1, [2, 3]]))"),
            "[1,[2,3]]"
        );
        // The copy is a distinct object at every level.
        assert_eq!(
            run(r"
                var source = {a: 1, b: {c: 2}};
                var copy = structuredClone(source);
                [copy !== source, copy.b !== source.b, copy.a].join('|')
            "),
            "true|true|1"
        );
        assert_eq!(run("structuredClone(undefined) === undefined"), "true");
        assert_eq!(run("String(structuredClone(NaN))"), "NaN");
        // A getter is invoked and its value copied, as the real algorithm does.
        assert_eq!(
            run(r"
                var source = {get g() { return 1; }};
                Object.keys(structuredClone(source)).join(',')
            "),
            "g"
        );
    }

    #[test]
    fn a_cycle_and_a_repeated_reference_both_survive() {
        assert_eq!(
            run(r"
                var source = {n: 1};
                source.self = source;
                var copy = structuredClone(source);
                copy.self === copy
            "),
            "true"
        );
        // A shared child stays shared in the copy.
        assert_eq!(
            run(r"
                var child = {v: 1};
                var source = {a: child, b: child};
                var copy = structuredClone(source);
                copy.a === copy.b
            "),
            "true"
        );
        assert_eq!(
            run(r"
                var list = [];
                list.push(list);
                var copy = structuredClone(list);
                copy[0] === copy
            "),
            "true"
        );
    }

    #[test]
    fn a_map_set_date_and_regexp_keep_their_brand_and_their_contents() {
        assert_eq!(
            run(r"
                var source = new Map([['k', 1]]);
                var copy = structuredClone(source);
                [copy instanceof Map, copy.get('k'), copy !== source].join('|')
            "),
            "true|1|true"
        );
        assert_eq!(
            run(r"
                var source = new Set([1, 2]);
                var copy = structuredClone(source);
                [copy instanceof Set, copy.has(2), copy !== source].join('|')
            "),
            "true|true|true"
        );
        assert_eq!(
            run(r"
                var source = new Date(1234);
                var copy = structuredClone(source);
                [copy instanceof Date, copy.getTime(), copy !== source].join('|')
            "),
            "true|1234|true"
        );
        assert_eq!(
            run(r"
                var source = /ab+/gi;
                var copy = structuredClone(source);
                [copy instanceof RegExp, copy.source, copy.flags, copy !== source].join('|')
            "),
            "true|ab+|gi|true"
        );
        // A Map key that is itself an object is cloned, so the copy's key is
        // not the source's key but does match on contents.
        assert_eq!(
            run(r"
                var key = {k: 1};
                var copy = structuredClone(new Map([[key, 'v']]));
                var keys = [];
                copy.forEach(function (value, k) { keys.push(k); });
                [keys.length, keys[0] !== key, copy.get(keys[0])].join('|')
            "),
            "1|true|v"
        );
    }

    #[test]
    fn transfer_options_detach_only_after_success_and_preserve_backing_graph() {
        assert_eq!(
            run(r"
            var b=new ArrayBuffer(8,{maxByteLength:16}), v=new Uint8Array(b,2,3), d=new DataView(b,1,4);v[0]=42;
            var invalid=[];try{structuredClone({b,f:function(){}},{transfer:[b]})}catch(e){invalid.push(e.name,b.byteLength)};
            try{structuredClone(b,{transfer:[b,b]})}catch(e){invalid.push(e.name,b.byteLength)};
            var c=structuredClone({a:b,b:b,v:v,alias:v,d:d},{transfer:new Set([b])});
            [invalid.join(','),b.byteLength,c.a===c.b,c.v===c.alias,c.v.buffer===c.a,c.d.buffer===c.a,c.v.byteOffset,c.v.length,c.d.byteOffset,c.d.byteLength,c.v[0],c.d.getUint8(1),c.a.byteLength,c.a.resizable,c.a.maxByteLength].join('|')
        "),
            "DataCloneError,8,DataCloneError,8|0|true|true|true|true|2|3|1|4|42|42|8|true|16"
        );
        assert_eq!(
            run(r"
            var log=[];for(var options of [null,5,{}, {transfer:null},{transfer:5},{transfer:{}},{transfer:[1]},{transfer:[{}]}]){try{structuredClone(1,options);log.push('ok')}catch(e){log.push(e.name)}};log.join(',')
        "),
            "ok,TypeError,ok,TypeError,TypeError,TypeError,TypeError,DataCloneError"
        );
    }

    #[test]
    fn clone_without_transfer_preserves_buffer_view_aliases_and_rejects_detached_sources() {
        assert_eq!(
            run(r"
            var b=new ArrayBuffer(8),v=new Uint8Array(b,2,3),d=new DataView(b,1,4);v[0]=42;
            var c=structuredClone({a:b,b:b,v:v,alias:v,d:d});c.v[0]=5;
            var error;structuredClone(b,{transfer:[b]});try{structuredClone(b)}catch(e){error=e.name};
            [c.a===c.b,c.v===c.alias,c.v.buffer===c.a,c.d.buffer===c.a,c.v.byteOffset,c.v.length,c.d.getUint8(1),c.a.byteLength,error].join(',')
        "),
            "true,true,true,true,2,3,5,8,DataCloneError"
        );
    }

    #[test]
    fn a_typed_array_and_a_buffer_are_copied_byte_for_byte() {
        assert_eq!(
            run(r"
                var source = new Uint8Array([1, 2, 3]);
                var copy = structuredClone(source);
                [copy instanceof Uint8Array, Array.from(copy).join(','), copy !== source].join('|')
            "),
            "true|1,2,3|true"
        );
        assert_eq!(
            run(r"
                var source = new ArrayBuffer(4);
                new Uint8Array(source)[0] = 5;
                var copy = structuredClone(source);
                [Object.prototype.toString.call(copy), new Uint8Array(copy)[0],
                 copy === source].join('|')
            "),
            "[object ArrayBuffer]|5|false"
        );
        // The typed-array copy is independent of its source.
        assert_eq!(
            run(r"
                var source = new Uint8Array([1]);
                var copy = structuredClone(source);
                copy[0] = 9;
                source[0]
            "),
            "1"
        );
    }

    #[test]
    fn a_function_symbol_or_promise_is_a_data_clone_error() {
        // Dropping these silently is the failure this API exists to prevent, so
        // each one throws by name.
        assert_eq!(
            run(r"
                function thrown(fn) { try { fn(); return 'no throw'; } catch (e) { return e.name; } }
                [thrown(function () { return structuredClone({f: function () {}}); }),
                 thrown(function () { return structuredClone(function () {}); }),
                 thrown(function () { return structuredClone(Symbol('s')); }),
                 thrown(function () { return structuredClone(Promise.resolve(1)); }),
                 thrown(function () { return structuredClone(new WeakMap()); }),
                 thrown(function () { return structuredClone(new Proxy({}, {})); })].join(',')
            "),
            "DataCloneError,DataCloneError,DataCloneError,DataCloneError,\
DataCloneError,DataCloneError"
        );
        // The thrown value is a real `DOMException`, so all three of the ways
        // code branches on an error work: `e.name`, `e instanceof DOMException`,
        // and `e instanceof Error` (which is true because WebIDL §3.14.1 hangs
        // `DOMException.prototype` off `%Error.prototype%`). Before this
        // interface existed the middle one was false for every Web API error in
        // the engine, which is the idiom `catch (e) { if (e instanceof
        // DOMException) ... }` depends on.
        assert_eq!(
            run(r"
                try { structuredClone(function () {}); } catch (e) {
                    [e instanceof DOMException, e instanceof Error, e.name, e.code,
                     String(e).split(':')[0]].join(',');
                }
            "),
            "true,true,DataCloneError,25,DataCloneError"
        );
        // A symbol *key* is skipped without error: the algorithm copies own
        // enumerable string-keyed properties.
        assert_eq!(
            run("JSON.stringify(structuredClone({[Symbol('k')]: 1, a: 2}))"),
            "{\"a\":2}"
        );
    }

    #[test]
    fn a_host_the_engine_does_not_clone_throws_rather_than_copying() {
        assert_eq!(
            run(r"
                function thrown(fn) { try { fn(); return 'no throw'; } catch (e) { return e.name; } }
                thrown(function () { return structuredClone(document); })
            "),
            "DataCloneError"
        );
    }
}
