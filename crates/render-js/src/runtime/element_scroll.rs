//! Canonical nested CSSOM scrolling state, never stored on a JS wrapper.
use super::{ElementScrollOffsets, JsRuntime};
use crate::value::{ErrorKind, NativeFunction};
use crate::{JsError, JsValue, ObjectId};
use render_dom::{Dom, NodeId};

fn clamp(value: f64, max: f32) -> f32 {
    #[allow(clippy::cast_possible_truncation)]
    if value.is_finite() {
        value.max(0.0).min(f64::from(max.max(0.0))) as f32
    } else {
        0.0
    }
}

impl JsRuntime {
    #[must_use]
    pub const fn element_scroll_offsets(&self) -> &ElementScrollOffsets {
        &self.element_scroll_offsets
    }
    #[must_use]
    pub const fn element_scroll_generation(&self) -> u64 {
        self.element_scroll_generation
    }
    pub fn take_pending_element_scroll(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.pending_element_scroll)
    }

    fn note_element_scroll(&mut self, node: NodeId) {
        self.element_scroll_generation = self.element_scroll_generation.saturating_add(1);
        self.projected_geometry = None;
        if !self.pending_element_scroll.contains(&node) {
            self.pending_element_scroll.push(node);
        }
    }

    fn set_nested_offset(&mut self, node: NodeId, offset: (f32, f32)) -> bool {
        let before = self
            .element_scroll_offsets
            .get(&node)
            .copied()
            .unwrap_or_default();
        if before.0.to_bits() == offset.0.to_bits() && before.1.to_bits() == offset.1.to_bits() {
            return false;
        }
        if offset.0.to_bits() == 0 && offset.1.to_bits() == 0 {
            self.element_scroll_offsets.remove(&node);
        } else {
            self.element_scroll_offsets.insert(node, offset);
        }
        self.note_element_scroll(node);
        true
    }

    pub(super) fn reconcile_element_scroll(&mut self) {
        let changes: Vec<_> = self
            .element_scroll_offsets
            .iter()
            .map(|(&node, &(x, y))| {
                let max = self
                    .element_metrics
                    .get(&node.as_u64())
                    .map_or((0.0, 0.0), |metrics| metrics.programmatic_scroll_max);
                (
                    node,
                    (clamp(f64::from(x), max.0), clamp(f64::from(y), max.1)),
                )
            })
            .collect();
        for (node, offset) in changes {
            self.set_nested_offset(node, offset);
        }
    }

    fn nested_offset(&mut self, dom: &Dom, node: NodeId) -> (f32, f32) {
        self.ensure_element_geometry(dom);
        if self.element_geometry_revision != Some(dom.revision()) {
            return (0.0, 0.0);
        }
        self.element_scroll_offsets
            .get(&node)
            .copied()
            .unwrap_or_default()
    }

    fn scroll_element_to(&mut self, dom: &Dom, node: NodeId, x: f64, y: f64) {
        self.ensure_element_geometry(dom);
        if self.element_geometry_revision != Some(dom.revision()) {
            return;
        }
        if let Some(m) = self.element_metrics.get(&node.as_u64()) {
            let max = m.programmatic_scroll_max;
            self.set_nested_offset(node, (clamp(x, max.0), clamp(y, max.1)));
        }
    }

    /// Consume the vertical wheel delta from the nearest scrolling ancestor
    /// outward. The remaining delta is the root viewport's responsibility.
    #[must_use]
    pub fn scroll_element_wheel(&mut self, dom: &Dom, mut target: NodeId, delta: f32) -> f32 {
        self.ensure_element_geometry(dom);
        if self.element_geometry_revision != Some(dom.revision()) || !delta.is_finite() {
            return delta;
        }
        loop {
            if let Some(m) = self.element_metrics.get(&target.as_u64()) {
                let max = m.wheel_scroll_max.1;
                if max > 0.0 {
                    let (x, y) = self
                        .element_scroll_offsets
                        .get(&target)
                        .copied()
                        .unwrap_or_default();
                    let accepted = (y + delta).clamp(0.0, max);
                    if self.set_nested_offset(target, (x, accepted)) {
                        // A discrete wheel selects one scrollport. At a boundary the next
                        // event chains outward; do not send residual motion to the root.
                        return 0.0;
                    }
                }
            }
            if delta.abs() < f32::EPSILON {
                return 0.0;
            }
            let Some(parent) = dom.parent(target) else {
                return delta;
            };
            target = parent;
        }
    }

    pub(in crate::runtime) fn element_scroll_property(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        args: &[JsValue],
        function: NativeFunction,
    ) -> Result<JsValue, JsError> {
        let node = self.require_element(dom, receiver)?;
        let (x, y) = self.nested_offset(dom, node);
        match function {
            NativeFunction::ElementScrollTopGet => Ok(JsValue::Number(f64::from(y))),
            NativeFunction::ElementScrollLeftGet => Ok(JsValue::Number(f64::from(x))),
            NativeFunction::ElementScrollTopSet | NativeFunction::ElementScrollLeftSet => {
                let value =
                    self.to_number_value(dom, args.first().unwrap_or(&JsValue::Undefined))?;
                if function == NativeFunction::ElementScrollTopSet {
                    self.scroll_element_to(dom, node, f64::from(x), value);
                } else {
                    self.scroll_element_to(dom, node, value, f64::from(y));
                }
                Ok(JsValue::Undefined)
            }
            _ => unreachable!(),
        }
    }

    fn read_scroll_args(
        &mut self,
        dom: &mut Dom,
        args: &[JsValue],
    ) -> Result<(Option<f64>, Option<f64>), JsError> {
        if args.len() >= 2 {
            return Ok((
                Some(self.to_number_value(dom, &args[0])?),
                Some(self.to_number_value(dom, &args[1])?),
            ));
        }
        match args.first() {
            None | Some(JsValue::Null | JsValue::Undefined) => Ok((None, None)),
            Some(JsValue::Object(options)) => {
                let behavior = self.get_member(dom, *options, "behavior")?;
                if !matches!(behavior, JsValue::Undefined)
                    && !matches!(
                        self.to_string_value(dom, &behavior)?.to_lossy().as_str(),
                        "auto" | "instant" | "smooth"
                    )
                {
                    return Err(JsError::type_error("Invalid scroll behavior"));
                }
                let left = self.get_member(dom, *options, "left")?;
                let left = if matches!(left, JsValue::Undefined) {
                    None
                } else {
                    Some(self.to_number_value(dom, &left)?)
                };
                let top = self.get_member(dom, *options, "top")?;
                let top = if matches!(top, JsValue::Undefined) {
                    None
                } else {
                    Some(self.to_number_value(dom, &top)?)
                };
                Ok((left, top))
            }
            _ => Err(JsError::type_error("Invalid scroll options")),
        }
    }

    pub(in crate::runtime) fn element_scroll_method(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        args: &[JsValue],
        function: NativeFunction,
    ) -> Result<JsValue, JsError> {
        let roots = std::iter::once(receiver)
            .chain(args.iter().filter_map(|arg| match arg {
                JsValue::Object(id) => Some(*id),
                _ => None,
            }))
            .collect::<Vec<_>>();
        self.with_transient_roots(&roots, |runtime| {
            let (promise, object) = runtime.create_promise_record()?;
            runtime.with_transient_roots(&[object], |runtime| {
                runtime.settle_element_scroll(dom, receiver, args, function, promise)
            })?;
            Ok(JsValue::Object(object))
        })
    }

    fn settle_element_scroll(
        &mut self,
        dom: &mut Dom,
        receiver: ObjectId,
        args: &[JsValue],
        function: NativeFunction,
        promise: usize,
    ) -> Result<(), JsError> {
        let operation = (|| {
            let node = self.require_element(dom, receiver)?;
            let (left, top) = self.read_scroll_args(dom, args)?;
            let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
            let (left, top) = (left.map(finite), top.map(finite));
            let (x, y) = self.nested_offset(dom, node);
            let (x, y) = (f64::from(x), f64::from(y));
            let (x, y) = if function == NativeFunction::ElementScrollBy {
                (x + left.unwrap_or(0.0), y + top.unwrap_or(0.0))
            } else {
                (left.unwrap_or(x), top.unwrap_or(y))
            };
            self.scroll_element_to(dom, node, x, y);
            Ok::<(), JsError>(())
        })();
        if let Err(error) = operation {
            let reason = if let Some(value) = error.thrown_value() {
                value.clone()
            } else {
                self.construct_standard_error(ErrorKind::TypeError, error.message())?
            };
            self.reject_promise(promise, &reason);
        } else {
            self.ensure_heap_capacity(1)?;
            let done = self
                .realm
                .create_object(Some(self.realm.object_prototype()));
            self.realm
                .set_property(done, "interrupted".to_owned(), JsValue::Boolean(false));
            self.resolve_promise(promise, &JsValue::Object(done));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::ObjectHost;
    use render_html::parse_document;

    #[test]
    fn scroll_option_getter_collection_keeps_receiver_and_result_promise() {
        let mut dom = parse_document("<!doctype html><div id=s></div>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime.execute(&mut dom,"var s=document.getElementById('s'); var options={get left(){for(var i=0;i<96;i++){var junk={i:i};}return 10},top:20};").unwrap();
        let Some(JsValue::Object(receiver)) = runtime.realm.global("s") else {
            panic!("missing receiver")
        };
        let Some(JsValue::Object(options)) = runtime.realm.global("options") else {
            panic!("missing options")
        };
        let discarded = runtime.realm.create_object(None);
        runtime.gc_threshold_objects = runtime.realm.object_count() + 8;
        let promise = runtime
            .element_scroll_method(
                &mut dom,
                receiver,
                &[JsValue::Object(options)],
                NativeFunction::ElementScrollTo,
            )
            .unwrap();
        assert!(runtime.realm.object(discarded).is_none());
        let JsValue::Object(promise) = promise else {
            panic!("missing promise")
        };
        assert!(matches!(
            runtime.realm.host_ref(promise),
            Some(ObjectHost::Promise(_))
        ));
        assert_eq!(runtime.transient_roots, [] as [ObjectId; 0]);
    }
}
