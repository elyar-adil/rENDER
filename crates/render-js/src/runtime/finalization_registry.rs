//! ECMA-262 26.2 native finalization cells, marked and cleaned by real GC.
use crate::value::{FinalizationCell, ObjectHost, WeakTarget, same_value};
use crate::{JsError, JsValue, ObjectId};
use render_dom::Dom;

use super::{JsRuntime, nested::InternalTask};

impl JsRuntime {
    pub(super) fn finalization_registry_construct(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let Some(JsValue::Object(callback)) = arguments.first() else {
            return Err(JsError::type_error(
                "FinalizationRegistry cleanup is not callable",
            ));
        };
        let callback = *callback;
        if !Self::is_callable_object(callback, &self.realm) {
            return Err(JsError::type_error(
                "FinalizationRegistry cleanup is not callable",
            ));
        }
        self.with_transient_roots(&[callback], |runtime| {
            let prototype = runtime.new_target_intrinsic_prototype(dom, constructor, |realm| {
                realm.finalization_registry_intrinsic_prototype()
            })?;
            runtime.transient_roots.push(prototype);
            runtime.ensure_heap_capacity(1)?;
            let registry = runtime.realm.create_object(Some(prototype));
            *runtime
                .realm
                .host_mut(registry)
                .expect("new registry is an object") = ObjectHost::FinalizationRegistry {
                cleanup: callback,
                cells: Vec::new(),
                cleanup_scheduled: false,
            };
            Ok(JsValue::Object(registry))
        })
    }

    pub(super) fn finalization_register(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if !matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::FinalizationRegistry { .. })
        ) {
            return Err(JsError::type_error(
                "FinalizationRegistry.register receiver lacks cells",
            ));
        }
        let target = arguments.first().unwrap_or(&JsValue::Undefined);
        let held = arguments.get(1).cloned().unwrap_or(JsValue::Undefined);
        let token = arguments.get(2).unwrap_or(&JsValue::Undefined);
        if !self.can_be_held_weakly(target) {
            return Err(JsError::type_error(
                "FinalizationRegistry target cannot be held weakly",
            ));
        }
        if same_value(target, &held) {
            return Err(JsError::type_error(
                "FinalizationRegistry held value cannot be the target",
            ));
        }
        let token = if matches!(token, JsValue::Undefined) {
            None
        } else if self.can_be_held_weakly(token) {
            WeakTarget::new(token)
        } else {
            return Err(JsError::type_error(
                "FinalizationRegistry token cannot be held weakly",
            ));
        };
        let target = WeakTarget::new(target);
        let Some(ObjectHost::FinalizationRegistry { cells, .. }) = self.realm.host_mut(receiver)
        else {
            unreachable!("receiver was checked")
        };
        if cells.len() >= self.limits.max_heap_objects {
            return Err(JsError::resource(
                "finalization registry cell limit exceeded",
            ));
        }
        cells.push(FinalizationCell {
            target,
            held,
            token,
        });
        Ok(JsValue::Undefined)
    }

    pub(super) fn finalization_unregister(
        &mut self,
        receiver: ObjectId,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        if !matches!(
            self.realm.host_ref(receiver),
            Some(ObjectHost::FinalizationRegistry { .. })
        ) {
            return Err(JsError::type_error(
                "FinalizationRegistry.unregister receiver lacks cells",
            ));
        }
        let token = arguments.first().unwrap_or(&JsValue::Undefined);
        if !self.can_be_held_weakly(token) {
            return Err(JsError::type_error(
                "FinalizationRegistry token cannot be held weakly",
            ));
        }
        let token = WeakTarget::new(token);
        let Some(ObjectHost::FinalizationRegistry { cells, .. }) = self.realm.host_mut(receiver)
        else {
            unreachable!("receiver was checked")
        };
        let before = cells.len();
        cells.retain(|cell| cell.token != token);
        let removed = cells.len() != before;
        if cells.len() < cells.capacity() / 4 {
            cells.shrink_to_fit();
        }
        Ok(JsValue::Boolean(removed))
    }

    /// The real GC has swept dead object generations. A still-live registry
    /// owns its held values until an ordinary cleanup task selects the cell.
    pub(super) fn queue_dead_finalizations(&mut self, registries: Vec<ObjectId>) {
        for registry in registries {
            let Some(ObjectHost::FinalizationRegistry { cells, .. }) =
                self.realm.host_ref(registry)
            else {
                continue;
            };
            let dead: Vec<_> = cells
                .iter()
                .map(|cell| {
                    (
                        cell.target
                            .as_ref()
                            .is_some_and(|target| target.upgrade(&self.realm).is_none()),
                        cell.token
                            .as_ref()
                            .is_some_and(|token| token.upgrade(&self.realm).is_none()),
                    )
                })
                .collect();
            let Some(ObjectHost::FinalizationRegistry {
                cells,
                cleanup_scheduled,
                ..
            }) = self.realm.host_mut(registry)
            else {
                unreachable!("registry survived the sweep")
            };
            for (cell, (target_dead, token_dead)) in cells.iter_mut().zip(dead) {
                if target_dead {
                    cell.target = None;
                }
                if token_dead {
                    cell.token = None;
                }
            }
            if !*cleanup_scheduled && cells.iter().any(|cell| cell.target.is_none()) {
                *cleanup_scheduled = true;
                self.schedule(InternalTask::FinalizationCleanup { registry });
            }
        }
    }

    /// A collection outside a running Page task can enqueue cleanup.
    /// The embedder must wake and drain this request even on an idle page.
    #[must_use]
    pub fn has_unqueued_finalization_cleanup(&self) -> bool {
        self.pending_timer_requests.iter().any(|request| {
            matches!(request, crate::TimerRequest::Schedule { id, .. }
                if matches!(self.internal_tasks.get(id), Some(InternalTask::FinalizationCleanup { .. })))
        })
    }

    /// A host resource limit may prevent a cleanup task from being queued.
    /// Release the orphan job root and let a later collection retry cleanup.
    /// Other runtime timers retain their existing error handling.
    pub fn abandon_unqueued_finalization_cleanup(&mut self, id: u64) {
        let Some(InternalTask::FinalizationCleanup { registry }) = self.internal_tasks.get(&id)
        else {
            return;
        };
        let registry = *registry;
        self.internal_tasks.remove(&id);
        if let Some(ObjectHost::FinalizationRegistry {
            cleanup_scheduled, ..
        }) = self.realm.host_mut(registry)
        {
            *cleanup_scheduled = false;
        }
    }

    /// Cleanup runs in a future host task, not during mark/sweep, and may call
    /// arbitrary JavaScript. A cell is removed before calling cleanup so
    /// unregister or a reentrant collector cannot deliver it twice.
    pub(super) fn run_finalization_cleanup(
        &mut self,
        dom: &mut Dom,
        registry: ObjectId,
    ) -> Result<(), JsError> {
        let realm = self.realm.object_realm(registry);
        self.with_transient_roots(&[registry], |runtime| {
            runtime.with_realm(realm, |runtime| {
                let outcome = runtime.finalization_cleanup_cells(dom, registry);
                if let Some(ObjectHost::FinalizationRegistry {
                    cells,
                    cleanup_scheduled,
                    ..
                }) = runtime.realm.host_mut(registry)
                {
                    *cleanup_scheduled = false;
                    if cells.iter().any(|cell| cell.target.is_none()) {
                        // An abrupt callback does not discard the other cells.
                        *cleanup_scheduled = true;
                        runtime.schedule(InternalTask::FinalizationCleanup { registry });
                    }
                    if let Some(ObjectHost::FinalizationRegistry { cells, .. }) =
                        runtime.realm.host_mut(registry)
                        && cells.len() < cells.capacity() / 4
                    {
                        cells.shrink_to_fit();
                    }
                }
                if let Err(error) = &outcome {
                    runtime.remember_escaped_error(error);
                    runtime.report_uncaught_error(dom, error);
                    runtime.remember_escaped_error(error);
                }
                outcome
            })
        })
    }

    fn finalization_cleanup_cells(
        &mut self,
        dom: &mut Dom,
        registry: ObjectId,
    ) -> Result<(), JsError> {
        loop {
            self.consume_step()?;
            let Some(ObjectHost::FinalizationRegistry { cleanup, cells, .. }) =
                self.realm.host_mut(registry)
            else {
                return Ok(());
            };
            let Some(index) = cells.iter().position(|cell| cell.target.is_none()) else {
                return Ok(());
            };
            let callback = *cleanup;
            let held = cells.swap_remove(index).held;
            // Once the cell has been removed, only the callback argument owns
            // the held value. Pin before arbitrary JS can trigger collection.
            let roots = self.transient_roots.len();
            self.pin_value(&held);
            let outcome = self.call(dom, callback, &[held]);
            self.transient_roots.truncate(roots);
            outcome?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TimerRequest;
    use render_html::parse_document;

    fn cleanup_timers(runtime: &mut JsRuntime) -> Vec<u64> {
        runtime
            .take_pending_timer_requests()
            .into_iter()
            .filter_map(|request| match request {
                TimerRequest::Schedule { id, .. } => Some(id),
                TimerRequest::Cancel { .. } => None,
            })
            .collect()
    }

    #[test]
    fn registry_native_descriptors_and_unregistration_brands() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let output=runtime.execute(&mut dom,r"
            var cb=()=>{}, r=new FinalizationRegistry(cb),o={}, t={}, out=[];
            out.push(Reflect.ownKeys(r).length, FinalizationRegistry.length,
                FinalizationRegistry.prototype.register.length,FinalizationRegistry.prototype.unregister.length,
                Object.prototype.toString.call(r),Object.getOwnPropertyDescriptor(FinalizationRegistry,'prototype').writable);
            var bad=[()=>FinalizationRegistry(cb),()=>new FinalizationRegistry({}),
                ()=>r.register(1,2),()=>r.register(o,o),()=>r.register(o,2,1),
                ()=>r.register(Symbol.for('a'),2),()=>r.unregister(Symbol.for('a')),
                ()=>r.unregister(),()=>FinalizationRegistry.prototype.register.call({},o,2),
                ()=>FinalizationRegistry.prototype.unregister.call(new Proxy(r,{}),o)];
            for(var f of bad){try{f();out.push(false)}catch(e){out.push(e instanceof TypeError)}}
            r.register(o,1,t);r.register(o,2,t);
            out.push(r.unregister(t),r.unregister(t));
            r.register(Symbol('x'),1,Symbol.iterator);out.push(r.unregister(Symbol.iterator));
            class F extends FinalizationRegistry{}
            function Alt(){} Alt.prototype=1;
            out.push(new F(cb) instanceof F,
                Object.getPrototypeOf(Reflect.construct(FinalizationRegistry,[cb],Alt))===FinalizationRegistry.prototype);
            out.join(',');
        ").unwrap().value.to_js_string().to_lossy();
        assert_eq!(
            output,
            "0,1,2,1,[object FinalizationRegistry],false,true,true,true,true,true,true,true,true,true,true,true,false,true,true,true"
        );
    }

    #[test]
    fn actual_collection_queues_once_and_callback_holds_registered_value() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        let global = runtime.realm.global_object();
        runtime.define_host_function(global, "forceGC", |runtime, _, _| {
            // Trigger the real collector during the cleanup callback itself.
            runtime.collect_garbage();
            Ok(JsValue::Undefined)
        });
        runtime
            .execute(
                &mut dom,
                r"
            var log=[], registry=new FinalizationRegistry(function(held) {
                'use strict'; forceGC(); log.push(this===undefined,held.answer);
            });
            var target={}, held={answer:42}; registry.register(target,held);
            target=null; held=null;
        ",
            )
            .unwrap();
        runtime.collect_garbage();
        runtime.collect_garbage();
        assert_eq!(
            runtime.execute(&mut dom, "log.length").unwrap().value,
            JsValue::Number(0.0)
        );
        let tasks = cleanup_timers(&mut runtime);
        assert_eq!(tasks.len(), 1);
        // The queue itself must keep the pending registry/callback/data live.
        runtime.execute(&mut dom, "registry=null;").unwrap();
        runtime.collect_garbage();
        runtime.fire_timer(&mut dom, tasks[0]).unwrap();
        runtime.collect_garbage();
        assert_eq!(cleanup_timers(&mut runtime), []);
        assert_eq!(
            runtime.execute(&mut dom, "log.join(',')").unwrap().value,
            JsValue::String("true,42".into())
        );
    }

    #[test]
    fn unregister_after_collection_prevents_pending_delivery_and_weak_symbol_is_collected() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime
            .execute(
                &mut dom,
                r"
            var log=[], registry=new FinalizationRegistry(held=>log.push(held));
            var token=Symbol('token');
            registry.register({},'removed',token);
            registry.register({},'removed twice',token);
            var target=Symbol('ephemeral');
            registry.register(target,'symbol');
            target=null;
        ",
            )
            .unwrap();
        runtime.collect_garbage();
        assert_eq!(
            runtime
                .execute(&mut dom, "registry.unregister(token)")
                .unwrap()
                .value,
            JsValue::Boolean(true)
        );
        assert_eq!(
            runtime
                .execute(&mut dom, "registry.unregister(token)")
                .unwrap()
                .value,
            JsValue::Boolean(false)
        );
        let tasks = cleanup_timers(&mut runtime);
        assert_eq!(tasks.len(), 1);
        runtime.fire_timer(&mut dom, tasks[0]).unwrap();
        assert_eq!(
            runtime.execute(&mut dom, "log.join(',')").unwrap().value,
            JsValue::String("symbol".into())
        );
    }

    #[test]
    fn strongly_reachable_target_and_unreachable_registry_are_not_finalized() {
        let mut dom = parse_document("<body>").dom;
        let mut runtime = JsRuntime::new(&dom);
        runtime.execute(&mut dom,r"
            var log=[], target={}, registry=new FinalizationRegistry(held=>log.push(held));
            registry.register(target,'live');
            (function(){var unreachable=new FinalizationRegistry(()=>log.push('discarded')); unreachable.register({},0);})();
        ").unwrap();
        runtime.collect_garbage();
        assert_eq!(cleanup_timers(&mut runtime), []);
        runtime.execute(&mut dom, "target=null;").unwrap();
        runtime.collect_garbage();
        let tasks = cleanup_timers(&mut runtime);
        assert_eq!(tasks.len(), 1);
        runtime.fire_timer(&mut dom, tasks[0]).unwrap();
        assert_eq!(
            runtime.execute(&mut dom, "log.join(',')").unwrap().value,
            JsValue::String("live".into())
        );
    }
}
