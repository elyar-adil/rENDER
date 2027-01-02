//! ECMA-262 26.1 native weak references, backed by the actual object arena.
use crate::value::{ObjectHost, WeakTarget};
use crate::{JsError, JsValue, ObjectId};
use render_dom::Dom;

use super::JsRuntime;

impl JsRuntime {
    fn add_to_kept_objects(&mut self, value: &JsValue) {
        match value {
            JsValue::Object(object) => {
                self.kept_weak_objects.insert(*object);
            }
            JsValue::Symbol(symbol) => {
                self.kept_weak_symbols.insert(symbol.id(), symbol.clone());
            }
            _ => unreachable!("only weakly holdable values enter the job keep-set"),
        }
    }

    /// ECMA-262 `ClearKeptObjects`. Embedders call this after a complete
    /// microtask checkpoint, never while a script, nested callback or suspended
    /// checkpoint is still executing (HTML 8.1.7.3).
    pub fn clear_kept_objects(&mut self) {
        self.kept_weak_objects.clear();
        self.kept_weak_symbols.clear();
    }

    pub(super) fn weak_ref_construct(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let target = arguments.first().cloned().unwrap_or(JsValue::Undefined);
        if !self.can_be_held_weakly(&target) {
            return Err(JsError::type_error("WeakRef target cannot be held weakly"));
        }
        let roots = self.transient_roots.len();
        self.pin_value(&target);
        let result = (|| {
            let prototype = self.new_target_intrinsic_prototype(dom, constructor, |realm| {
                realm.weak_ref_intrinsic_prototype()
            })?;
            self.transient_roots.push(prototype);
            self.ensure_heap_capacity(1)?;
            let reference = self.realm.create_object(Some(prototype));
            *self
                .realm
                .host_mut(reference)
                .expect("new reference is an object") =
                ObjectHost::WeakRef(WeakTarget::new(&target).expect("validated weak target"));
            self.add_to_kept_objects(&target);
            Ok(JsValue::Object(reference))
        })();
        self.transient_roots.truncate(roots);
        result
    }

    pub(super) fn weak_ref_deref(&mut self, receiver: ObjectId) -> Result<JsValue, JsError> {
        let Some(ObjectHost::WeakRef(target)) = self.realm.host_ref(receiver) else {
            return Err(JsError::type_error(
                "WeakRef.prototype.deref receiver lacks weak target",
            ));
        };
        let Some(value) = target.upgrade(&self.realm) else {
            return Ok(JsValue::Undefined);
        };
        self.add_to_kept_objects(&value);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use render_html::parse_document;

    #[test]
    fn weak_ref_internal_brand_and_intrinsic_prototype() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let result = runtime.execute(&mut dom, r"
            var o={}, r=new WeakRef(o), out=[];
            out.push(r.deref()===o,Reflect.ownKeys(r).length,
                WeakRef.length,WeakRef.prototype.deref.length,
                WeakRef.prototype.deref.name,Object.prototype.toString.call(r));
            out.push(Object.getOwnPropertyDescriptor(WeakRef,'prototype').writable);
            var invalid=[()=>WeakRef(o),()=>new WeakRef(1),()=>new WeakRef(Symbol.for('bad')),
                ()=>WeakRef.prototype.deref.call({}),()=>WeakRef.prototype.deref.call(new Proxy(r,{})),
                ()=>new WeakRef.prototype.deref()];
            for(var f of invalid){try{f();out.push(false)}catch(e){out.push(e instanceof TypeError)}}
            class W extends WeakRef{}
            function Alternate(){} Alternate.prototype=null;
            out.push(new W(o) instanceof W,
                Object.getPrototypeOf(Reflect.construct(WeakRef,[o],Alternate))===WeakRef.prototype);
            out.join(',');
        ").unwrap().value.to_js_string().to_lossy();
        assert_eq!(
            result,
            "true,0,1,0,deref,[object WeakRef],false,true,true,true,true,true,true,true,true"
        );
    }

    #[test]
    fn kept_object_survives_current_job_but_not_end_of_checkpoint_or_slot_reuse() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let target = runtime
            .execute(
                &mut dom,
                r"
            var object={answer:42}, ref=new WeakRef(object);
            var active=object; object=null; active;
        ",
            )
            .unwrap()
            .value;
        let JsValue::Object(target) = target else {
            panic!("target object")
        };
        runtime.execute(&mut dom, "active=null;").unwrap();
        runtime.collect_garbage();
        assert!(runtime.realm.object(target).is_some());
        assert_eq!(
            runtime
                .execute(&mut dom, "ref.deref().answer")
                .unwrap()
                .value,
            JsValue::Number(42.0)
        );
        runtime.clear_kept_objects();
        runtime.collect_garbage();
        assert!(runtime.realm.object(target).is_none());
        for _ in 0..128 {
            runtime.realm.create_object(None);
        }
        assert_eq!(
            runtime.execute(&mut dom, "ref.deref()").unwrap().value,
            JsValue::Undefined
        );
    }

    #[test]
    fn unregistered_symbol_has_weak_allocation_and_well_known_symbol_is_live() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            var symbol=Symbol('unique'), ref=new WeakRef(symbol),
                wellKnown=new WeakRef(Symbol.iterator);
            var same=ref.deref()===symbol; symbol=null;
        ",
            )
            .unwrap();
        assert_eq!(runtime.realm.global("same"), Some(JsValue::Boolean(true)));
        runtime.collect_garbage();
        assert_eq!(
            runtime
                .execute(&mut dom, "typeof ref.deref()")
                .unwrap()
                .value,
            JsValue::String("symbol".into())
        );
        runtime.clear_kept_objects();
        runtime.collect_garbage();
        assert_eq!(
            runtime.execute(&mut dom, "ref.deref()").unwrap().value,
            JsValue::Undefined
        );
        assert_eq!(
            runtime
                .execute(&mut dom, "wellKnown.deref()===Symbol.iterator")
                .unwrap()
                .value,
            JsValue::Boolean(true)
        );
    }
}
