use super::{
    FunctionKind, JsObject, JsSymbol, JsValue, ObjectId, PropertyDescriptor, PropertyMap,
    PropertyNameKey, Realm,
};
use render_dom::Dom;
use url::Url;

fn fresh_realm() -> Realm {
    let dom = Dom::new();
    Realm::bootstrap(dom.document(), &Url::parse("about:blank").unwrap())
}

#[test]
fn mutating_function_slots_does_not_affect_other_functions_or_their_prototypes() {
    let mut realm = fresh_realm();
    let first = realm.user_function(0, "first", 1, FunctionKind::Normal, false);
    let second = realm.user_function(1, "second", 2, FunctionKind::Normal, false);
    let Some(JsValue::Object(prototype)) = realm.get_property(first, "prototype") else {
        panic!("missing function prototype");
    };
    assert_eq!(
        realm.get_property(prototype, "constructor"),
        Some(JsValue::Object(first))
    );
    assert!(!realm.delete_property(first, "prototype"));
    assert!(!realm.set_property_str(first, "length", JsValue::Null));
    assert!(realm.define_property(
        first,
        "name",
        PropertyDescriptor::data(JsValue::Boolean(true))
    ));
    assert!(realm.set_property_str(first, "added", JsValue::Null));
    assert!(realm.delete_property(first, "length"));
    assert!(realm.set_property_str(first, "length", JsValue::Number(7.0)));
    assert_eq!(
        realm.own_property_names(first).unwrap(),
        ["name", "prototype", "added", "length"]
    );
    assert_eq!(
        realm.get_property(first, "name"),
        Some(JsValue::Boolean(true))
    );
    assert_eq!(
        realm.own_property_names(second).unwrap(),
        ["length", "name", "prototype"]
    );
    assert_eq!(
        realm.get_property(second, "name"),
        Some(JsValue::String("second".into()))
    );
    assert_eq!(
        realm.get_property(second, "length"),
        Some(JsValue::Number(2.0))
    );
    realm.remove_method_prototype(second);
    assert_eq!(
        realm.own_property_names(second).unwrap(),
        ["length", "name"]
    );
}

#[test]
fn preserves_order_across_replacement_deletion_and_promotion_to_a_hash_table() {
    let mut realm = fresh_realm();
    let record = realm.create_ordinary_object();
    // Hidden non-enumerable own properties have the same chronological order
    // as other string keys. Array indices are sorted separately.
    realm.define_hidden_data(record, "zeta", JsValue::Undefined);
    for key in ["b", "1", "a", "c", "0", "d"] {
        assert!(realm.set_property_str(record, key, JsValue::Undefined));
    }
    realm.define_hidden_data(record, "alpha", JsValue::Undefined);
    assert!(realm.delete_property(record, "a"));
    assert!(realm.set_property_str(record, "a", JsValue::Null));
    assert!(realm.set_property_str(record, "b", JsValue::Null));
    assert_eq!(
        realm.own_property_names(record).unwrap(),
        ["0", "1", "zeta", "b", "c", "d", "alpha", "a"]
    );
    for key in ["i", "j", "h", "2", "g", "e", "f", "k"] {
        assert!(realm.set_property_str(record, key, JsValue::Null));
    }
    assert!(realm.delete_property(record, "i"));
    assert!(realm.set_property_str(record, "i", JsValue::Null));
    assert!(realm.define_property(
        record,
        "c",
        PropertyDescriptor::data(JsValue::Boolean(true))
    ));
    assert_eq!(
        realm.own_property_names(record).unwrap(),
        [
            "0", "1", "2", "zeta", "b", "c", "d", "alpha", "a", "j", "h", "g", "e", "f", "k", "i"
        ]
    );
    assert_eq!(
        realm.get_property(record, "c"),
        Some(JsValue::Boolean(true))
    );
}

#[test]
fn tracing_includes_dense_symbol_accessor_and_private_references() {
    let mut object = JsObject::default();
    let data = |index| PropertyDescriptor::data(JsValue::Object(ObjectId(index)));
    let accessor = |index| PropertyDescriptor {
        getter: Some(ObjectId(index)),
        setter: Some(ObjectId(index + 1)),
        ..PropertyDescriptor::builtin(JsValue::Undefined)
    };
    object.properties.insert("obj", data(1));
    object.properties.insert("accessor", accessor(2));
    object
        .elements
        .extend([None, Some(data(4).into()), Some(accessor(5).into())]);
    object
        .symbols
        .insert(1, (JsSymbol::well_known("@@iterator"), data(7)));
    object.define_private_method(1, accessor(8));
    object.set_private_field(1, JsValue::Object(ObjectId(10)));
    let mut visited = Vec::new();
    object.visit_property_object_references(|id| visited.push(id.0));
    visited.sort_unstable();
    assert_eq!(visited, (1..=10).collect::<Vec<_>>());
}

#[test]
fn dense_slots_keep_holes_distinct_from_undefined_across_descriptor_changes() {
    let mut realm = fresh_realm();
    let array = realm.create_array();
    let getter = realm.arrow_function(0, "get 0", 0, FunctionKind::Normal);
    realm.store_array_elements(array, [Some(JsValue::Undefined), None, Some(JsValue::Null)]);
    assert!(realm.has_own_string_key(array, "0"));
    assert!(!realm.has_own_string_key(array, "1"));
    assert_eq!(
        realm.own_property_names(array).unwrap(),
        ["0", "2", "length"]
    );
    let accessor = PropertyDescriptor {
        getter: Some(getter),
        writable: false,
        ..PropertyDescriptor::builtin(JsValue::Undefined)
    };
    assert!(realm.define_property(array, "0", accessor.clone()));
    assert_eq!(realm.own_property(array, "0"), Some(accessor));
    assert_eq!(realm.own_getter(array, "0"), Some(getter));
    assert_eq!(realm.dense_array_data(array, 0), None);
    assert_eq!(realm.set_dense_array_data(array, 0, JsValue::Null), None);
    assert!(realm.define_property(array, "0", PropertyDescriptor::data(JsValue::Boolean(true))));
    assert_eq!(realm.own_getter(array, "0"), None);
    assert_eq!(
        realm.dense_array_data(array, 0),
        Some(JsValue::Boolean(true))
    );
    assert!(realm.prevent_extensions(array));
    assert_eq!(
        realm.set_dense_array_data(array, 0, JsValue::Null),
        Some(Ok(()))
    );
    assert_eq!(
        realm.set_dense_array_data(array, 1, JsValue::Null),
        Some(Err(()))
    );
    let frozen = PropertyDescriptor {
        writable: false,
        configurable: false,
        ..PropertyDescriptor::data(JsValue::Null)
    };
    assert!(realm.define_property(array, "2", frozen.clone()));
    assert!(!realm.delete_property(array, "2"));
    assert_eq!(
        realm.set_dense_array_data(array, 2, JsValue::Undefined),
        Some(Err(()))
    );
    assert!(!realm.define_property(array, "2", PropertyDescriptor::data(JsValue::Undefined)));
    assert_eq!(realm.own_property(array, "2"), Some(frozen));
    assert!(realm.delete_property(array, "0"));
    assert!(!realm.has_own_string_key(array, "0"));
}

/// Compare private bytes of the test process while retaining representative
/// objects. Creating them directly isolates object storage from parser, bytecode
/// and environment costs. Keep the references alive through the traversal.
#[test]
#[ignore = "manual memory and property traversal benchmark"]
fn retained_object_storage() {
    const COUNT: usize = 60_000;
    eprintln!(
        "JsObject={} PropertyMap={} PropertyNameKey={} PropertyDescriptor={} JsValue={}",
        size_of::<JsObject>(),
        size_of::<PropertyMap>(),
        size_of::<PropertyNameKey>(),
        size_of::<PropertyDescriptor>(),
        size_of::<JsValue>()
    );
    let mut realm = fresh_realm();
    let start = realm.objects().len();
    let begin = std::time::Instant::now();
    for i in 0..COUNT {
        let constructor = realm.user_function(i, "", 0, FunctionKind::Normal, false);
        let arrow = realm.arrow_function(i, "", 1, FunctionKind::Normal);
        let record = realm.create_ordinary_object();
        assert!(realm.set_property_str(record, "target", JsValue::Object(constructor)));
        if i % 3 > 0 {
            assert!(realm.set_property_str(record, "value", JsValue::Object(arrow)));
        }
        if i % 3 == 2 {
            assert!(realm.set_property_str(record, "done", JsValue::Boolean(false)));
        }
        realm.create_array();
    }
    let created = begin.elapsed();
    let count = realm.objects().len() - start;
    assert_eq!(count, 5 * COUNT);
    let begin = std::time::Instant::now();
    let mut references = 0;
    for (_, object) in realm.objects().iter().skip(start) {
        object.visit_property_object_references(|id| {
            std::hint::black_box(id);
            references += 1;
        });
    }
    assert_eq!(references, COUNT * 3 + COUNT * 2 / 3);
    eprintln!(
        "objects={count} created={created:?} references={references} traced={:?}",
        begin.elapsed()
    );
    std::hint::black_box(realm);
}

/// Arguments objects all have an own @@iterator. Retaining them isolates
/// symbol property storage from transient binding and interpreter allocations.
#[test]
#[ignore = "manual arguments object storage benchmark"]
fn retained_arguments_storage() {
    const COUNT: usize = 80_000;
    let mut realm = fresh_realm();
    let callee = realm.user_function(0, "callee", 0, FunctionKind::Normal, false);
    let start = realm.objects().len();
    let begin = std::time::Instant::now();
    for _ in 0..COUNT {
        realm.create_arguments_object(None, &[], callee);
    }
    let created = begin.elapsed();
    let count = realm.objects().len() - start;
    assert_eq!(count, COUNT);
    let begin = std::time::Instant::now();
    let mut references = 0;
    for (_, object) in realm.objects().iter().skip(start) {
        object.visit_property_object_references(|id| {
            std::hint::black_box(id);
            references += 1;
        });
    }
    assert_eq!(references, COUNT * 3);
    eprintln!(
        "objects={count} created={created:?} references={references} traced={:?}",
        begin.elapsed()
    );
    std::hint::black_box(realm);
}

/// Retain values in dense array storage and in the interpreter's usual
/// `Vec<JsValue>` representation, then read the last slot of each array.
#[test]
#[ignore = "manual dense array and primitive value memory benchmark"]
fn retained_value_storage() {
    const LEN: usize = 32_768;
    const ARRAYS: usize = 64;
    let mut realm = fresh_realm();
    let begin = std::time::Instant::now();
    let mut values = Vec::with_capacity(LEN * ARRAYS);
    let mut arrays = Vec::new();
    for _ in 0..ARRAYS {
        let array = realm.create_array();
        for i in 0..LEN {
            let value = JsValue::Number(f64::from(u32::try_from(i).unwrap()));
            realm.push_array_literal_element(array, Some(value.clone()));
            values.push(value);
        }
        realm.finish_array_literal(array);
        arrays.push(array);
    }
    let created = begin.elapsed();
    let begin = std::time::Instant::now();
    for array in arrays {
        assert_eq!(
            realm.dense_array_data(array, LEN - 1),
            values.last().cloned()
        );
    }
    eprintln!(
        "values={} created={created:?} arrays={ARRAYS} traced={:?}",
        values.len(),
        begin.elapsed()
    );
    std::hint::black_box((values, realm));
}

#[test]
fn html_dda_brand_does_not_leak_through_recycled_object_generations() {
    use super::{CollectionFilter, ObjectArena, ObjectHost};
    let mut arena = ObjectArena::default();
    let dom = Dom::new();
    let branded = arena.allocate(JsObject {
        host: ObjectHost::LiveCollection {
            root: dom.document(),
            filter: CollectionFilter::AllElements,
            memo: None,
        },
        ..JsObject::default()
    });
    assert!(branded.is_html_dda());
    assert!(arena.get(branded.0).is_some());
    assert_eq!(arena.sweep(&[false], |_| {}, |_| {}), 1);
    let ordinary = arena.allocate(JsObject::default());
    assert_eq!(branded.slot(), ordinary.slot());
    assert!(!ordinary.is_html_dda());
    assert_ne!(branded, ordinary);
    assert!(arena.get(branded.0).is_none());
    assert!(arena.get(ordinary.0).is_some());
    assert_eq!(arena.sweep(&[false], |_| {}, |_| {}), 1);
    let branded_again = arena.allocate(JsObject {
        host: ObjectHost::LiveCollection {
            root: dom.document(),
            filter: CollectionFilter::AllElements,
            memo: None,
        },
        ..JsObject::default()
    });
    assert_eq!(branded_again.slot(), ordinary.slot());
    assert!(branded_again.is_html_dda());
    assert_ne!(branded_again, ordinary);
    assert_ne!(branded_again, branded);
    assert!(arena.get(branded_again.0).is_some());
}

#[test]
fn empty_accessor_kind_uses_existing_descriptor_padding() {
    // Compare to the previous layout, rather than assuming a host word size.
    #[allow(dead_code)]
    struct PreviousDescriptor {
        value: JsValue,
        writable: bool,
        getter: Option<ObjectId>,
        setter: Option<ObjectId>,
        enumerable: bool,
        configurable: bool,
    }
    assert_eq!(
        size_of::<PropertyDescriptor>(),
        size_of::<PreviousDescriptor>()
    );
}
