//! ECMAScript and Web API built-ins, grouped by specification area.
//!
//! Each file owns one API domain: its `NativeFunction` dispatch arms, its
//! `impl JsRuntime` methods, and its private helpers. Adding a new Web API
//! means adding a variant to `crate::value::NativeFunction`, creating
//! the value where the host object is built, and handling it in this
//! domain's `dispatch_*_native` match. `global_fns.rs` holds the residual
//! global-object functions and stays exhaustive over the enum so that a
//! missed arm is a compile error, not a runtime gap.
//!
//! Native dispatch is a fallthrough chain rooted in
//! `JsRuntime::call_native_dispatch`; `fetch.rs` currently sits at the head
//! and hands unmatched functions to `dom.rs`.

pub(super) mod array;
pub(super) mod atomics;
pub(super) mod bigint;
pub(super) mod blob;
pub(crate) mod canvas;
pub(super) mod collections;
pub(super) mod data_view;
pub(super) mod date;
pub(super) mod dom;
pub(super) mod dom_character_data;
pub(super) mod dom_collections;
mod dom_dialog;
pub(super) mod dom_document;
pub(super) mod dom_exception;
pub(super) mod dom_forms;
mod dom_offset;
pub(super) mod dom_range;
pub(super) mod dom_selection;
pub(super) mod encoding;
pub(super) mod events;
pub(super) mod explicit_resource;
pub(super) mod fetch;
pub(super) mod focus;
pub(super) mod function;
pub(super) mod global_fns;
pub(super) mod hyperlink;
pub(crate) mod intl;
pub(super) mod iterator;
pub(super) mod json;
pub(super) mod math;
pub(crate) mod media_source;
pub(super) mod object;
pub(super) mod observers;
pub(super) mod promise;
pub(super) mod proxy;
pub(super) mod reflect;
pub(super) mod reflect_table;
pub(super) mod regexp;
pub(super) mod regexp_symbols;
pub(super) mod set_methods;
pub(super) mod shadow_realm;
pub(super) mod storage;
pub(super) mod string;
pub(super) mod structured_clone;
pub(super) mod style;
pub(crate) mod temporal;
pub(super) mod timers;
pub(super) mod typed_array;
pub(super) mod url;
pub(super) mod video;
