//! The internal ECMAScript `ForInIterator`: snapshot each object's own keys
//! on first visit, re-read its descriptor at the actual step, and only then
//! mark the string key visited. Prototypes are visited lazily, and ordinary
//! and Proxy internal methods use the same runtime dispatch.

use super::JsRuntime;
use super::builtins::array::MAX_MATERIALIZED_ELEMENTS;
use super::builtins::object::PropertyName;
use crate::value::ObjectHost;
use crate::{JsError, JsValue, ObjectId};
use render_dom::Dom;
use std::collections::{HashSet, VecDeque};

/// Current object is the only GC-managed reference here. A synchronous
/// caller protects it in transient roots; a suspended coroutine stores it in
/// a traced, compiler-owned binding. IDs in `seen_objects` are only guards.
#[derive(Debug)]
pub(super) struct ForInCursor {
    pub(super) current: Option<ObjectId>,
    loaded: bool,
    remaining: VecDeque<String>,
    visited: HashSet<String>,
    seen_objects: HashSet<ObjectId>,
}

impl JsRuntime {
    pub(super) fn create_for_in_cursor(&mut self, value: &JsValue) -> Result<ForInCursor, JsError> {
        let current = if matches!(value, JsValue::Null | JsValue::Undefined) {
            None
        } else {
            Some(self.to_object(value)?)
        };
        Ok(ForInCursor {
            current,
            loaded: false,
            remaining: VecDeque::new(),
            visited: HashSet::new(),
            seen_objects: current.into_iter().collect(),
        })
    }

    /// ECMA-262 `CreateForInIterator` and `%ForInIteratorPrototype%.next`.
    /// A proxy trap may run arbitrary JavaScript/GC; protect each newly
    /// encountered object through the call, then let the caller root the
    /// returned cursor's current object before running the loop body.
    pub(super) fn next_for_in_property(
        &mut self,
        dom: &mut Dom,
        cursor: &mut ForInCursor,
    ) -> Result<Option<String>, JsError> {
        let pinned = self.transient_roots.len();
        if let Some(object) = cursor.current {
            self.transient_roots.push(object);
        }
        let result = (|| {
            while let Some(object) = cursor.current {
                let ordinary = matches!(self.realm.host_ref(object), Some(ObjectHost::Ordinary));
                if !cursor.loaded {
                    self.consume_step()?;
                    let keys = self.own_string_keys(dom, object)?;
                    if keys.len() > MAX_MATERIALIZED_ELEMENTS {
                        return Err(JsError::resource(
                            "for-in key list exceeds the materialization bound",
                        ));
                    }
                    cursor.remaining = keys.into();
                    cursor.loaded = true;
                }
                while let Some(key) = cursor.remaining.pop_front() {
                    self.consume_step()?;
                    if cursor.visited.contains(&key) {
                        continue;
                    }
                    // Looking at the flag is sufficient for an ordinary
                    // object. Exotic objects still execute their real
                    // `[[GetOwnProperty]]` internal method, including traps.
                    let enumerable = if ordinary {
                        self.realm.ordinary_own_enumerable(object, &key)
                    } else {
                        self.own_descriptor(dom, object, &PropertyName::String(key.clone()))?
                            .map(|descriptor| descriptor.enumerable)
                    };
                    if let Some(enumerable) = enumerable {
                        if cursor.visited.len() >= MAX_MATERIALIZED_ELEMENTS {
                            return Err(JsError::resource(
                                "for-in visited keys exceed the materialization bound",
                            ));
                        }
                        // A present, non-enumerable property also shadows the
                        // same prototype key. A deleted property does not.
                        cursor.visited.insert(key.clone());
                        if enumerable {
                            return Ok(Some(key));
                        }
                    }
                }
                self.consume_step()?;
                cursor.current = self.prototype_of(dom, object)?;
                cursor.loaded = false;
                if let Some(next) = cursor.current {
                    if !cursor.seen_objects.insert(next) {
                        return Err(JsError::resource("cyclic for-in prototype traversal"));
                    }
                    self.transient_roots.push(next);
                }
            }
            Ok(None)
        })();
        self.transient_roots.truncate(pinned);
        result
    }
}
