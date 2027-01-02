#![allow(
    clippy::cast_precision_loss,
    clippy::match_same_arms,
    clippy::too_many_lines
)]

//! `ClassDefinitionEvaluation`: constructor/prototype wiring, method and
//! accessor installation, instance/static field initialization, `super`
//! lookup, and private-name access.
//!
//! Classes are represented as ordinary constructible `UserFunction` objects
//! whose [`ClassFunction`] metadata carries the home object (for `super`),
//! the parent constructor (for derived construction), the instance-field
//! definitions, and the class's private-name registry. The registry is also
//! reachable lexically: private access resolves the written `#name` through
//! the active call's class frame, which arrows inherit from the function
//! they execute inside.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use render_dom::Dom;

use crate::JsError;
use crate::JsErrorKind;
use crate::JsSymbol;
use crate::JsValue;
use crate::ObjectId;
use crate::parser::ClassElement;
use crate::parser::ClassElementKind;
use crate::parser::Expr;
use crate::parser::FunctionKind;
use crate::parser::PropertyKey;
use crate::parser::VariableKind;
use crate::runtime::JsRuntime;
use crate::runtime::builtins::object::PropertyName;
use crate::runtime::types::Binding;
use crate::runtime::types::ClassFieldDefinition;
use crate::runtime::types::ClassFieldKey;
use crate::runtime::types::ClassFrame;
use crate::runtime::types::ClassFunction;
use crate::runtime::types::EnvironmentRecord;
use crate::runtime::types::FunctionFlags;
use crate::runtime::types::PrivateScope;
use crate::runtime::types::ThisContext;
use crate::value::ObjectHost;
use crate::value::PropertyDescriptor;

/// Heritage validated once, together with the real lexical private-name scope.
/// A resumable class keeps its object identities rooted in hidden bindings
/// until property-key evaluation has completed.
#[derive(Clone, Debug)]
pub(super) struct PreparedClass {
    pub(super) super_constructor: Option<ObjectId>,
    pub(super) super_prototype: Option<ObjectId>,
    pub(super) derived: bool,
    private_names: Rc<PrivateScope>,
}

impl JsRuntime {
    /// The class metadata of the innermost active class function.
    pub(super) fn class_frame(&self) -> Option<Rc<ClassFunction>> {
        self.class_frames
            .last()
            .and_then(|frame| frame.function.clone())
    }

    /// Resolve a private name through the lexically enclosing class scopes.
    fn private_id(&self, name: &str) -> Result<u64, JsError> {
        self.class_frames
            .last()
            .and_then(|frame| frame.private_scope.as_ref())
            .and_then(|scope| scope.resolve(name))
            .ok_or_else(|| {
                JsError::new(
                    JsErrorKind::Syntax,
                    format!("private name #{name} is not declared in this class"),
                    None,
                )
            })
    }

    /// `ClassDefinitionEvaluation` (§15.7.14) for a class declaration or
    /// expression. The class-name binding, when present, is initialized by
    /// the caller (declaration) or via the pushed class scope (expression).
    pub(super) fn evaluate_class(
        &mut self,
        dom: &mut Dom,
        name: Option<&str>,
        super_class: Option<&Expr>,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        self.evaluate_class_with_function_name(dom, name, name, super_class, elements)
    }

    /// An anonymous class that takes its name from `NamedEvaluation`. The
    /// constructor carries `function_name`, but the class binds no name inside
    /// its own body, which is what a named class expression does.
    pub(super) fn evaluate_anonymous_class_named(
        &mut self,
        dom: &mut Dom,
        function_name: &str,
        super_class: Option<&Expr>,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        self.evaluate_class_with_function_name(
            dom,
            None,
            Some(function_name),
            super_class,
            elements,
        )
    }

    /// Evaluates a class with its inner binding (`name`) and its constructor's
    /// `name` kept separate, since `NamedEvaluation` supplies only the latter.
    fn evaluate_class_with_function_name(
        &mut self,
        dom: &mut Dom,
        name: Option<&str>,
        function_name: Option<&str>,
        super_class: Option<&Expr>,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        self.push_class_scope(name);
        let result =
            self.evaluate_class_in_active_scope(dom, name, function_name, super_class, elements);
        self.environment.pop();
        result
    }

    /// The immutable inner name is in its TDZ while heritage is evaluated.
    /// A coroutine pushes this same scope before its first suspension.
    pub(super) fn push_class_scope(&mut self, name: Option<&str>) {
        // 1. The class scope holds the immutable inner name binding. It exists
        // while the heritage is evaluated, when the binding is still in its
        // temporal dead zone (§15.7.14 steps 2-8).
        let mut class_environment = EnvironmentRecord {
            function_scope: false,
            ..EnvironmentRecord::default()
        };
        if let Some(name) = name {
            class_environment.bindings.insert(
                Rc::from(name),
                Binding {
                    value: JsValue::Undefined,
                    mutable: false,
                    initialized: false,
                    kind: VariableKind::Const,
                },
            );
        }
        self.environment
            .push(Rc::new(RefCell::new(class_environment)));
    }

    /// Finish the class in its already-active lexical scope, keeping
    /// temporary constructor/prototype values rooted across script and GC.
    /// The caller owns restoration of the environment, including abrupt exits.
    pub(super) fn evaluate_class_in_active_scope(
        &mut self,
        dom: &mut Dom,
        name: Option<&str>,
        function_name: Option<&str>,
        super_class: Option<&Expr>,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        let roots = self.transient_roots.len();
        let result = self.evaluate_class_in_scope(dom, name, function_name, super_class, elements);
        self.transient_roots.truncate(roots);
        result
    }

    /// The body of `ClassDefinitionEvaluation`, run inside the class scope.
    fn evaluate_class_in_scope(
        &mut self,
        dom: &mut Dom,
        name: Option<&str>,
        function_name: Option<&str>,
        super_class: Option<&Expr>,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        let prepared = self.prepare_class(dom, super_class, elements)?;
        let frame = self.class_key_frame(&prepared);
        self.class_frames.push(frame);
        let result = self.finish_prepared_class_in_active_frame(
            dom,
            name,
            function_name,
            &prepared,
            elements,
        );
        self.class_frames.pop();
        result
    }

    /// Validate heritage and reserve the private names before any key is
    /// evaluated. The caller keeps the returned prototype roots alive.
    pub(super) fn prepare_class(
        &mut self,
        dom: &mut Dom,
        super_class: Option<&Expr>,
        elements: &[ClassElement],
    ) -> Result<PreparedClass, JsError> {
        // 2. Heritage: the parent constructor and the prototype of the new
        // class's prototype object.
        let (super_constructor, super_prototype) = match super_class {
            None => (None, Some(self.realm.object_prototype())),
            Some(expression) => {
                let value = self.evaluate(dom, expression)?;
                match value {
                    JsValue::Null => (None, None),
                    // A user arrow, method, generator, or async function has no
                    // [[Construct]], so it cannot be extended (§15.7.14 step 6.a).
                    JsValue::Object(object) if self.is_constructor(object) => {
                        // The evaluated heritage may itself be a temporary
                        // anonymous class or a callable proxy. Root it before
                        // a superclass prototype getter can allocate.
                        self.transient_roots.push(object);
                        // `Get(superclass, "prototype")` runs a getter, and the
                        // result must be an object or null (§15.7.14 step 7.a).
                        let prototype = match self.get_member(dom, object, "prototype")? {
                            JsValue::Object(prototype) => Some(prototype),
                            JsValue::Null => None,
                            _ => {
                                return Err(JsError::type_error(
                                    "Class extends value does not have valid prototype property",
                                ));
                            }
                        };
                        if let Some(prototype) = prototype {
                            // A getter may return a prototype that is not yet
                            // reachable from the constructor's properties.
                            self.transient_roots.push(prototype);
                        }
                        (Some(object), prototype)
                    }
                    _ => {
                        return Err(JsError::type_error(
                            "Class extends value is not a constructor or null",
                        ));
                    }
                }
            }
        };
        let derived = super_class.is_some();

        // 3. Reserve a private-name id for every `#name` in the body, so
        // fields, methods, and accessors of one class share identity. The
        // scope chains to the lexically enclosing class, letting a nested
        // class body reach outer private names.
        let mut names: BTreeMap<String, u64> = BTreeMap::new();
        for element in elements {
            if let PropertyKey::Private(element_name) = &element.key
                && !names.contains_key(element_name)
            {
                names.insert(element_name.clone(), self.next_private_id);
                self.next_private_id = self.next_private_id.saturating_add(1);
            }
        }
        let private_names = Rc::new(PrivateScope {
            names,
            outer: self
                .class_frames
                .last()
                .and_then(|frame| frame.private_scope.clone()),
        });

        Ok(PreparedClass {
            super_constructor,
            super_prototype,
            derived,
            private_names,
        })
    }

    pub(super) fn class_key_frame(&self, prepared: &PreparedClass) -> ClassFrame {
        // The class body itself is a lexical private-name scope: nested
        // class expressions defined in keys, methods, or initializers see
        // this class's names.
        // Heritage and computed keys run in the enclosing code, so they keep its
        // function context.
        let this_context = self
            .class_frames
            .last()
            .map(|frame| frame.this_context)
            .unwrap_or_default();
        ClassFrame {
            function: None,
            private_scope: Some(prepared.private_names.clone()),
            this_context,
            // Class bodies are always strict mode code (ECMA-262 11.2.1).
            strict: true,
        }
    }

    /// Finish evaluation in the same private frame as the computed keys.
    /// Normal classes resolve all keys here; resumable classes substitute
    /// only already-converted property keys, which have no user effects.
    pub(super) fn finish_prepared_class_in_active_frame(
        &mut self,
        dom: &mut Dom,
        binding: Option<&str>,
        function_name: Option<&str>,
        prepared: &PreparedClass,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        self.evaluate_class_body_inner(
            dom,
            function_name,
            binding,
            prepared.super_constructor,
            prepared.super_prototype,
            prepared.derived,
            &prepared.private_names,
            elements,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_class_body_inner(
        &mut self,
        dom: &mut Dom,
        name: Option<&str>,
        binding: Option<&str>,
        super_constructor: Option<ObjectId>,
        super_prototype: Option<ObjectId>,
        derived: bool,
        private_names: &Rc<PrivateScope>,
        elements: &[ClassElement],
    ) -> Result<JsValue, JsError> {
        // 4. Resolve every property key once, in source order, before any
        // method or field uses it. Computed keys are evaluated exactly once.
        let mut resolved_keys = Vec::with_capacity(elements.len());
        for element in elements {
            let key = match &element.key {
                PropertyKey::Static(key) => ResolvedKey::Named(key.as_str().to_owned()),
                PropertyKey::Computed(expression) => {
                    let value = self.evaluate(dom, expression)?;
                    let key_roots = self.transient_roots.len();
                    self.pin_value(&value);
                    let key = self.to_property_key_value(dom, value);
                    self.transient_roots.truncate(key_roots);
                    match key? {
                        JsValue::Symbol(symbol) => ResolvedKey::Symbol(symbol),
                        other => ResolvedKey::Named((other.to_js_string()).to_key()),
                    }
                }
                PropertyKey::Private(private) => ResolvedKey::Private(
                    *private_names
                        .names
                        .get(private)
                        .expect("private names were pre-registered"),
                    private.clone(),
                ),
                PropertyKey::Spread => {
                    return Err(JsError::new(
                        JsErrorKind::Syntax,
                        "spread is not valid in a class body",
                        None,
                    ));
                }
            };
            resolved_keys.push(key);
        }

        // 5. The constructor function: the explicit element or the default.
        let constructor_element = elements
            .iter()
            .find(|element| !element.is_static && element.kind == ClassElementKind::Constructor);
        let (parameters, body) = match constructor_element {
            Some(element) => (element.parameters.clone(), element.body.clone()),
            None => (Vec::new(), std::sync::Arc::default()),
        };
        // Every auto-accessor has its own storage identity even when a
        // later public accessor shadows it. It is never a public field.
        let backing_ids: Vec<Option<u64>> = elements
            .iter()
            .map(|element| {
                if element.kind == ClassElementKind::AutoAccessor {
                    let id = self.next_private_id;
                    self.next_private_id = self.next_private_id.saturating_add(1);
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        let fields: Vec<ClassFieldDefinition> = elements
            .iter()
            .zip(&resolved_keys)
            .zip(&backing_ids)
            .filter(|((element, _), _)| {
                !element.is_static
                    && matches!(
                        element.kind,
                        ClassElementKind::Field | ClassElementKind::AutoAccessor
                    )
            })
            .map(|((element, key), backing)| ClassFieldDefinition {
                key: if let Some(id) = backing {
                    ClassFieldKey::AutoAccessor(*id, element_name(key))
                } else {
                    match key {
                        ResolvedKey::Named(key) => ClassFieldKey::Named(key.clone()),
                        ResolvedKey::Symbol(symbol) => ClassFieldKey::Symbol(symbol.clone()),
                        ResolvedKey::Private(id, name) => ClassFieldKey::Private(*id, name.clone()),
                    }
                },
                initializer: element.initializer.clone(),
            })
            .collect();
        let class_metadata = Rc::new(ClassFunction {
            home_object: None,
            constructor_object: None,
            default_derived: derived && constructor_element.is_none(),
            derived,
            fields,
            private_names: private_names.clone(),
            constructor: true,
            environment: self.environment.clone(),
        });
        let constructor_name = name.unwrap_or("");
        let constructor = self.create_function_meta(
            Some(constructor_name),
            &parameters,
            &body,
            FunctionFlags {
                arrow: false,
                strict: true,
                class: Some(class_metadata),
                kind: FunctionKind::Normal,
                method: false,
            },
        )?;
        let JsValue::Object(constructor) = constructor else {
            return Err(JsError::type_error("class constructor allocation failed"));
        };
        self.transient_roots.push(constructor);
        let prototype = self
            .realm
            .get_property(constructor, "prototype")
            .and_then(|value| match value {
                JsValue::Object(prototype) => Some(prototype),
                _ => None,
            })
            .unwrap_or_else(|| self.realm.create_ordinary_object());
        self.transient_roots.push(prototype);
        self.realm.set_prototype(prototype, super_prototype);
        // Class prototypes and constructors link both ways; the class
        // constructor's `prototype` is non-writable, unlike ordinary
        // functions.
        self.realm.configure_class_prototype(constructor, prototype);
        // The constructor's [[HomeObject]] is the class prototype, so field
        // initializers and constructor bodies resolve `super.x` there.
        if let Some(ObjectHost::UserFunction(index)) = self.realm.host(constructor) {
            let function = Rc::make_mut(
                self.functions
                    .get_mut(index)
                    .expect("new class constructor"),
            );
            if let Some(class) = function.class.take() {
                let updated = Rc::new(ClassFunction {
                    home_object: Some(prototype),
                    constructor_object: Some(constructor),
                    ..(*class).clone()
                });
                function.class = Some(updated);
            }
        }
        if let Some(super_constructor) = super_constructor {
            self.realm
                .set_prototype(constructor, Some(super_constructor));
        }

        // 6. Methods and accessors, in source order.
        for ((element, key), backing) in elements.iter().zip(&resolved_keys).zip(&backing_ids) {
            if let Some(storage) = backing {
                let home = if element.is_static {
                    constructor
                } else {
                    prototype
                };
                self.install_auto_accessor(home, key, *storage)?;
                continue;
            }
            match element.kind {
                ClassElementKind::Method | ClassElementKind::Get | ClassElementKind::Set => {}
                _ => continue,
            }
            let home = if element.is_static {
                constructor
            } else {
                prototype
            };
            let metadata = Rc::new(ClassFunction {
                home_object: Some(home),
                constructor_object: None,
                default_derived: false,
                derived: false,
                fields: Vec::new(),
                private_names: private_names.clone(),
                constructor: false,
                environment: self.environment.clone(),
            });
            // SetFunctionName with a prefix: an accessor is named `get x` or `set x`.
            let method_name = match element.kind {
                ClassElementKind::Get => format!("get {}", element_name(key)),
                ClassElementKind::Set => format!("set {}", element_name(key)),
                _ => element_name(key),
            };
            let method = self.create_function_meta(
                Some(&method_name),
                &element.parameters,
                &element.body,
                FunctionFlags {
                    arrow: false,
                    strict: true,
                    class: Some(metadata),
                    kind: FunctionKind::new(element.is_async, element.is_generator),
                    method: false,
                },
            )?;
            self.attach_function_source(&method, &element.source);
            let JsValue::Object(method) = method else {
                continue;
            };
            // Methods and accessors are not constructors, so they have no
            // `prototype` (only a generator method keeps one).
            if !element.is_generator {
                self.realm.remove_method_prototype(method);
            }
            self.install_class_element(home, key, element.kind, method)?;
        }

        // 7. Initialize the inner class-name binding. Static fields and blocks run
        // after this, so they can name the class they belong to.
        if let Some(binding) = binding {
            self.environment
                .last()
                .expect("class scope was pushed")
                .borrow_mut()
                .bindings
                .insert(
                    Rc::from(binding),
                    Binding {
                        value: JsValue::Object(constructor),
                        mutable: false,
                        initialized: true,
                        kind: VariableKind::Const,
                    },
                );
        }

        // 8. Static fields and initialization blocks, in source order. Their
        // [[HomeObject]] is the constructor, so `super.x` reads from its parent.
        self.class_frames.push(ClassFrame {
            function: Some(Rc::new(ClassFunction {
                home_object: Some(constructor),
                constructor_object: None,
                default_derived: false,
                derived: false,
                fields: Vec::new(),
                private_names: private_names.clone(),
                constructor: false,
                environment: self.environment.clone(),
            })),
            private_scope: Some(private_names.clone()),
            // A static element is a method of the constructor: `super.x` is
            // allowed, `super()` is not.
            this_context: ThisContext {
                function: true,
                method: true,
                derived_constructor: false,
                class_field_initializer: false,
            },
            strict: true,
        });
        // Class static initialization runs in its own function-like context.
        // Its new.target is undefined even when the entire class is being
        // evaluated inside another constructor.
        self.new_target_stack.push(JsValue::Undefined);
        let result =
            self.define_static_elements(dom, constructor, elements, &resolved_keys, &backing_ids);
        self.new_target_stack.pop();
        self.class_frames.pop();
        result?;

        Ok(JsValue::Object(constructor))
    }

    /// Evaluate the static fields and initialization blocks of a class body,
    /// in source order, against the constructor they initialize.
    fn define_static_elements(
        &mut self,
        dom: &mut Dom,
        constructor: ObjectId,
        elements: &[ClassElement],
        resolved_keys: &[ResolvedKey],
        backing_ids: &[Option<u64>],
    ) -> Result<(), JsError> {
        for ((element, key), backing) in elements.iter().zip(resolved_keys).zip(backing_ids) {
            if !element.is_static {
                continue;
            }
            match element.kind {
                ClassElementKind::Field | ClassElementKind::AutoAccessor => {
                    let value = match &element.initializer {
                        Some(initializer) => self.in_field_initializer(|runtime| {
                            runtime.with_this(JsValue::Object(constructor), |runtime| {
                                runtime.evaluate_named(dom, initializer, &element_name(key))
                            })
                        })?,
                        None => JsValue::Undefined,
                    };
                    if let Some(storage) = backing {
                        self.realm.set_private_field(constructor, *storage, value);
                    } else {
                        self.define_field(dom, constructor, key, value)?;
                    }
                }
                ClassElementKind::StaticBlock => {
                    self.with_this(JsValue::Object(constructor), |runtime| {
                        // A static block is function-like: its own `let`/`const`
                        // and `var` declarations are local to it.
                        runtime.instantiate_statements(&element.body)?;
                        // The block's own `using` resources live in the scope `with_this` made.
                        let scope = runtime.environment.last().cloned();
                        let result = runtime.evaluate_statements(dom, &element.body);
                        match scope {
                            Some(scope) => runtime.dispose_scope(dom, &scope, result),
                            None => result,
                        }
                    })?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Run `body` as a class field initializer, where a direct eval may not use
    /// `arguments` (ECMA-262 19.2.1.1 step 7). The flag is set on the frame of
    /// the class's static elements, and restored when `body` returns.
    fn in_field_initializer<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, JsError>,
    ) -> Result<T, JsError> {
        let previous = self
            .class_frames
            .last_mut()
            .map(|frame| std::mem::replace(&mut frame.this_context.class_field_initializer, true));
        let result = body(self);
        if let (Some(previous), Some(frame)) = (previous, self.class_frames.last_mut()) {
            frame.this_context.class_field_initializer = previous;
        }
        result
    }

    /// Run `body` with `this` bound to `value` in a temporary environment,
    /// restoring the previous environment afterwards.
    fn with_this<T>(
        &mut self,
        value: JsValue,
        body: impl FnOnce(&mut Self) -> Result<T, JsError>,
    ) -> Result<T, JsError> {
        let mut environment = EnvironmentRecord {
            function_scope: true,
            ..EnvironmentRecord::default()
        };
        environment.bindings.insert(
            self.this_binding_key.clone(),
            Binding {
                value,
                mutable: false,
                initialized: true,
                kind: VariableKind::Var,
            },
        );
        self.environment.push(Rc::new(RefCell::new(environment)));
        let result = body(self);
        self.environment.pop();
        result
    }

    fn install_auto_accessor(
        &mut self,
        target: ObjectId,
        key: &ResolvedKey,
        storage: u64,
    ) -> Result<(), JsError> {
        self.ensure_heap_capacity(2)?;
        let prototype = self.realm.function_intrinsic_prototype();
        for setter in [false, true] {
            let callable = self.realm.create_object(Some(prototype));
            self.transient_roots.push(callable);
            if let Some(host) = self.realm.host_mut(callable) {
                *host = ObjectHost::AutoAccessor { storage, setter };
            }
            let name = format!(
                "{} {}",
                if setter { "set" } else { "get" },
                element_name(key)
            );
            self.realm
                .install_function_metadata(callable, &name, usize::from(setter));
            self.install_class_element(
                target,
                key,
                if setter {
                    ClassElementKind::Set
                } else {
                    ClassElementKind::Get
                },
                callable,
            )?;
        }
        Ok(())
    }

    pub(super) fn call_auto_accessor(
        &mut self,
        storage: u64,
        setter: bool,
        receiver: &JsValue,
        arguments: &[JsValue],
    ) -> Result<JsValue, JsError> {
        let JsValue::Object(object) = receiver else {
            return Err(JsError::type_error(
                "auto-accessor receiver is not an object",
            ));
        };
        let Some(value) = self.realm.private_field(*object, storage) else {
            return Err(JsError::type_error(
                "auto-accessor receiver does not have its backing field",
            ));
        };
        if setter {
            let value = arguments.first().cloned().unwrap_or(JsValue::Undefined);
            self.realm.set_private_field(*object, storage, value);
            Ok(JsValue::Undefined)
        } else {
            Ok(value.clone())
        }
    }

    /// Define one method/accessor on a class prototype or constructor.
    /// Accessors merge with an earlier accessor of the opposite kind, and
    /// private elements land in the object's private-method table.
    fn install_class_element(
        &mut self,
        target: ObjectId,
        key: &ResolvedKey,
        kind: ClassElementKind,
        method: ObjectId,
    ) -> Result<(), JsError> {
        let (getter, setter) = match kind {
            ClassElementKind::Get => (Some(method), None),
            ClassElementKind::Set => (None, Some(method)),
            _ => (None, None),
        };
        let descriptor = if getter.is_some() || setter.is_some() {
            let existing = match key {
                ResolvedKey::Named(key) => self.realm.own_property(target, key),
                ResolvedKey::Symbol(symbol) => self.realm.own_symbol_property(target, symbol),
                ResolvedKey::Private(id, _) => self.realm.own_private_method(target, *id),
            };
            PropertyDescriptor {
                empty_accessor: false,
                getter: getter.or(existing.as_ref().and_then(|d| d.getter)),
                setter: setter.or(existing.as_ref().and_then(|d| d.setter)),
                value: JsValue::Undefined,
                writable: false,
                enumerable: false,
                configurable: true,
            }
        } else {
            PropertyDescriptor {
                empty_accessor: false,
                getter: None,
                setter: None,
                value: JsValue::Object(method),
                writable: true,
                enumerable: false,
                configurable: true,
            }
        };
        if self.define_class_element(target, key, descriptor) {
            Ok(())
        } else {
            // DefinePropertyOrThrow (§7.3.8): a public element the target refuses,
            // such as a static `prototype` of a class, is a TypeError.
            Err(JsError::type_error(
                "class element cannot be defined on its target",
            ))
        }
    }

    /// Define one class field on `object` (`DefineField`, ECMA-262 7.3.33): a
    /// public field is `CreateDataPropertyOrThrow`, so a static field named
    /// `prototype` is refused, and a private field is a private element.
    fn define_field(
        &mut self,
        dom: &mut Dom,
        object: ObjectId,
        key: &ResolvedKey,
        value: JsValue,
    ) -> Result<(), JsError> {
        match key {
            ResolvedKey::Named(name) => {
                let key = PropertyName::String(name.clone());
                self.create_data_field_or_throw(dom, object, &key, value)
            }
            ResolvedKey::Symbol(symbol) => {
                let key = PropertyName::Symbol(symbol.clone());
                self.create_data_field_or_throw(dom, object, &key, value)
            }
            ResolvedKey::Private(id, _) => {
                self.realm.set_private_field(object, *id, value);
                Ok(())
            }
        }
    }

    /// Define a class element on `target`. Private elements always land in the
    /// object's private-method table; public ones report whether the property
    /// definition was accepted.
    fn define_class_element(
        &mut self,
        target: ObjectId,
        key: &ResolvedKey,
        descriptor: PropertyDescriptor,
    ) -> bool {
        match key {
            ResolvedKey::Named(key) => self.realm.define_property(target, key.clone(), descriptor),
            ResolvedKey::Symbol(symbol) => self
                .realm
                .define_symbol_property(target, symbol, descriptor),
            ResolvedKey::Private(id, _) => {
                self.realm.define_private_method(target, *id, descriptor);
                true
            }
        }
    }

    /// Initialize a class's instance fields on `instance`, evaluating each
    /// initializer in the class's captured scope with `this = instance`.
    pub(super) fn run_instance_fields(
        &mut self,
        dom: &mut Dom,
        class: &Rc<ClassFunction>,
        instance: ObjectId,
    ) -> Result<(), JsError> {
        // InitializeInstanceElements (ECMA-262 7.3.34): the class's private
        // methods and accessors become own private elements of the instance
        // before any field is defined. They live on the class prototype, which
        // is the constructor's [[HomeObject]].
        let methods = class
            .home_object
            .map(|prototype| self.realm.private_method_entries(prototype))
            .unwrap_or_default();
        for (id, descriptor) in methods {
            // PrivateMethodOrAccessorAdd: a non-extensible object takes no new
            // private elements, so the element cannot be added.
            if self.realm.has_own_private_element(instance, id)
                || !self.realm.is_extensible(instance)
            {
                return Err(JsError::type_error(
                    "private methods cannot be added to this object",
                ));
            }
            self.realm.define_private_method(instance, id, descriptor);
        }
        if class.fields.is_empty() {
            return Ok(());
        }
        let previous_environment =
            std::mem::replace(&mut self.environment, class.environment.clone());
        self.suspended_environments.push(previous_environment);
        // Field initializers run with `this` bound and the class's own
        // private scope visible to nested classes they may define.
        self.class_frames.push(ClassFrame {
            function: Some(class.clone()),
            private_scope: Some(class.private_names.clone()),
            this_context: ThisContext {
                function: true,
                method: true,
                derived_constructor: false,
                class_field_initializer: true,
            },
            strict: true,
        });
        // InitializeInstanceElements invokes field initializer functions,
        // rather than evaluating expressions in the constructor's function
        // environment. Their new.target is undefined; direct eval and arrows
        // must observe/capture it, while the actual constructor retains its
        // own target after initialization.
        self.new_target_stack.push(JsValue::Undefined);
        let result = self.with_this(JsValue::Object(instance), |runtime| {
            for field in &class.fields {
                let value = match &field.initializer {
                    Some(initializer) => {
                        runtime.evaluate_named(dom, initializer, &field_name(&field.key))?
                    }
                    None => JsValue::Undefined,
                };
                match &field.key {
                    ClassFieldKey::Named(name) => {
                        let key = PropertyName::String(name.clone());
                        runtime.create_data_field_or_throw(dom, instance, &key, value)?;
                    }
                    ClassFieldKey::Symbol(symbol) => {
                        let key = PropertyName::Symbol(symbol.clone());
                        runtime.create_data_field_or_throw(dom, instance, &key, value)?;
                    }
                    ClassFieldKey::Private(id, _) | ClassFieldKey::AutoAccessor(id, _) => {
                        // PrivateFieldAdd (ECMA-262 7.3.29): an element the
                        // object already has (from a base constructor that
                        // returned it) is an error, not an overwrite.
                        // PrivateFieldAdd likewise refuses a non-extensible object.
                        if runtime.realm.has_own_private_element(instance, *id)
                            || !runtime.realm.is_extensible(instance)
                        {
                            return Err(JsError::type_error(
                                "private field cannot be added to this object",
                            ));
                        }
                        runtime.realm.set_private_field(instance, *id, value);
                    }
                }
            }
            Ok(())
        });
        // The frame and environment are restored on failure too, so an
        // initializer that throws leaves the caller's context intact.
        self.new_target_stack.pop();
        self.class_frames.pop();
        self.environment = self.suspended_environments.pop().unwrap_or_default();
        result
    }

    /// Give an object-literal method or accessor its `[[HomeObject]]`, the object
    /// literal itself, so `super.name` in its body reads from that object's
    /// prototype (ECMA-262 13.2.5.4 `MethodDefinitionEvaluation`). The method is not
    /// a constructor, as a class method is not, so its metadata says so.
    pub(super) fn set_method_home_object(&mut self, method: &JsValue, home: ObjectId) {
        let JsValue::Object(method) = method else {
            return;
        };
        let Some(ObjectHost::UserFunction(index)) = self.realm.host(*method) else {
            return;
        };
        let private_names = self
            .class_frames
            .last()
            .and_then(|frame| frame.private_scope.clone())
            .unwrap_or_default();
        let metadata = Rc::new(ClassFunction {
            home_object: Some(home),
            private_names,
            environment: self.environment.clone(),
            ..ClassFunction::default()
        });
        if let Some(function) = self.functions.get_mut(index) {
            Rc::make_mut(function).class = Some(metadata);
        }
    }

    /// `super.property` read: the value found on the home object's prototype
    /// chain, with accessors invoked on the current receiver.
    pub(super) fn read_super_property(
        &mut self,
        dom: &mut Dom,
        property: &str,
    ) -> Result<JsValue, JsError> {
        let receiver = self.current_this()?;
        let base = self.super_prototype()?;
        self.read_from_base(dom, base, property, receiver)
    }

    /// The base of a super reference: the home object's prototype, taken when the
    /// reference is made (ECMA-262 `GetSuperBase`). `None` when that prototype is null.
    pub(super) fn super_prototype(&self) -> Result<Option<ObjectId>, JsError> {
        let class = self.class_frame().ok_or_else(|| {
            JsError::new(JsErrorKind::Syntax, "'super' keyword unexpected here", None)
        })?;
        let Some(home) = class.home_object else {
            return Err(JsError::new(
                JsErrorKind::Syntax,
                "'super' keyword unexpected here",
                None,
            ));
        };
        Ok(self.realm.get_prototype(home))
    }

    /// The parts of `super[key]` in the order ECMA-262 13.3.7.1 evaluates them:
    /// `this` is checked, then the key expression runs, then the base is taken.
    /// The key is returned unconverted, so the caller converts it at the point the
    /// reference is used.
    pub(super) fn super_computed_parts(
        &mut self,
        dom: &mut Dom,
        property: &Expr,
    ) -> Result<(Option<ObjectId>, JsValue, JsValue), JsError> {
        let receiver = self.current_this()?;
        let key = self.evaluate(dom, property)?;
        let base = self.super_prototype()?;
        Ok((base, receiver, key))
    }

    /// `[[Get]]` of `property` from a super base, with `receiver` as `this`. A null
    /// base throws, since `GetValue` applies `ToObject` to it (ECMA-262 6.2.5.5).
    pub(super) fn read_from_base(
        &mut self,
        dom: &mut Dom,
        base: Option<ObjectId>,
        property: &str,
        receiver: JsValue,
    ) -> Result<JsValue, JsError> {
        let Some(base) = base else {
            return Err(JsError::type_error(format!(
                "Cannot read properties of null (reading '{property}')"
            )));
        };
        self.get_property_from(
            dom,
            base,
            &PropertyName::String(property.to_owned()),
            receiver,
        )
    }

    /// `super[symbol]`: a read of a symbol key from the home object's prototype.
    /// Nothing a symbol names triggers a deferred namespace (import defer).
    pub(super) fn read_super_symbol(
        &mut self,
        dom: &mut Dom,
        base: Option<ObjectId>,
        receiver: JsValue,
        symbol: &crate::JsSymbol,
    ) -> Result<JsValue, JsError> {
        let Some(base) = base else {
            return Err(JsError::type_error(
                "Cannot read properties of null (reading a symbol)",
            ));
        };
        self.get_property_from(dom, base, &PropertyName::Symbol(symbol.clone()), receiver)
    }

    /// `super.property = value` and `super[symbol] = value` run the
    /// actual base [[Set]] with the original receiver. In particular a
    /// symbol-keyed receiver descriptor does not evaluate a deferred module.
    pub(super) fn write_super_property(
        &mut self,
        dom: &mut Dom,
        base: Option<ObjectId>,
        receiver: JsValue,
        property: &PropertyName,
        value: JsValue,
    ) -> Result<(), JsError> {
        let Some(base) = base else {
            return Err(JsError::type_error("Cannot set properties of null"));
        };
        if self.set_value_with_receiver(dom, base, property, value, receiver)?
            || !self.code_is_strict()
        {
            Ok(())
        } else {
            Err(JsError::type_error("super property is not writable"))
        }
    }

    /// `object.#name` read.
    pub(super) fn read_private(
        &mut self,
        dom: &mut Dom,
        object: &JsValue,
        name: &str,
    ) -> Result<JsValue, JsError> {
        let id = self.private_id(name)?;
        let JsValue::Object(object) = object else {
            return Err(JsError::type_error(format!(
                "Cannot read private member #{name} from a non-object"
            )));
        };
        if let Some(value) = self.realm.private_field(*object, id) {
            return Ok(value.clone());
        }
        if let Some(descriptor) = self.realm.find_private_method(*object, id) {
            if descriptor.is_accessor() {
                let Some(getter) = descriptor.getter else {
                    return Err(JsError::type_error(format!(
                        "Cannot read private member #{name}: no getter"
                    )));
                };
                return self.call_with_this(dom, getter, &[], JsValue::Object(*object));
            }
            return Ok(descriptor.value);
        }
        Err(JsError::type_error(format!(
            "Cannot read private member #{name} from an object whose class did not declare it"
        )))
    }

    /// `object.#name = value`.
    pub(super) fn write_private(
        &mut self,
        dom: &mut Dom,
        object: &JsValue,
        name: &str,
        value: JsValue,
    ) -> Result<(), JsError> {
        let id = self.private_id(name)?;
        let JsValue::Object(object) = object else {
            return Err(JsError::type_error(format!(
                "Cannot write private member #{name} to a non-object"
            )));
        };
        if self.realm.has_private_field(*object, id) {
            self.realm.set_private_field(*object, id, value);
            return Ok(());
        }
        if let Some(descriptor) = self.realm.find_private_method(*object, id) {
            if descriptor.is_accessor() {
                let Some(setter) = descriptor.setter else {
                    return Err(JsError::type_error(format!(
                        "Cannot write private member #{name}: no setter"
                    )));
                };
                self.call_with_this(dom, setter, &[value], JsValue::Object(*object))?;
                return Ok(());
            }
            return Err(JsError::type_error(format!(
                "Cannot assign to private method #{name}"
            )));
        }
        Err(JsError::type_error(format!(
            "Cannot write private member #{name} to an object whose class did not declare it"
        )))
    }

    /// `#name in object`.
    pub(super) fn private_in(&self, object: &JsValue, name: &str) -> Result<bool, JsError> {
        let id = self.private_id(name)?;
        let JsValue::Object(object) = object else {
            return Err(JsError::type_error(format!(
                "Cannot use 'in' operator to search for '#{name}' in a non-object"
            )));
        };
        Ok(self.realm.has_private_field(*object, id)
            || self.realm.find_private_method(*object, id).is_some())
    }
}

/// A class element key resolved once at class-definition time.
/// The name `SetFunctionName` gives a class element with this key (§15.4.4 and
/// §15.7.14): a symbol key contributes `[description]`, a private name `#name`.
fn element_name(key: &ResolvedKey) -> String {
    match key {
        ResolvedKey::Named(key) => key.clone(),
        ResolvedKey::Symbol(symbol) => symbol
            .description()
            .map_or_else(String::new, |description| {
                format!("[{}]", description.to_key())
            }),
        ResolvedKey::Private(_, private) => format!("#{private}"),
    }
}

/// The name a field initializer's anonymous function takes (`NamedEvaluation`).
fn field_name(key: &ClassFieldKey) -> String {
    match key {
        ClassFieldKey::Named(key) => key.clone(),
        ClassFieldKey::Symbol(symbol) => symbol
            .description()
            .map_or_else(String::new, |description| {
                format!("[{}]", description.to_key())
            }),
        ClassFieldKey::Private(_, private) => format!("#{private}"),
        ClassFieldKey::AutoAccessor(_, name) => name.clone(),
    }
}

enum ResolvedKey {
    Named(String),
    Symbol(JsSymbol),
    Private(u64, String),
}

impl std::fmt::Debug for ResolvedKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Named(name) => write!(formatter, "{name}"),
            Self::Symbol(symbol) => write!(formatter, "{symbol:?}"),
            Self::Private(_, name) => write!(formatter, "#{name}"),
        }
    }
}
