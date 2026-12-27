//! Array and arguments elements normally use the three default data attributes.
//! Keep the plain value in the slot and allocate a descriptor only when script
//! defines different attributes or installs an accessor. A missing slot is a
//! hole, distinct from a present `undefined`.

use super::{JsValue, PropertyDescriptor};

#[derive(Clone, Debug)]
pub(super) enum DenseElement {
    Value(JsValue),
    Detailed(Box<PropertyDescriptor>),
}

impl From<PropertyDescriptor> for DenseElement {
    fn from(property: PropertyDescriptor) -> Self {
        if property.writable
            && property.enumerable
            && property.configurable
            && !property.is_accessor()
        {
            Self::Value(property.value)
        } else {
            Self::Detailed(Box::new(property))
        }
    }
}

impl DenseElement {
    pub(super) fn property(&self) -> PropertyRef<'_> {
        match self {
            Self::Value(value) => PropertyRef::Value(value),
            Self::Detailed(descriptor) => PropertyRef::Detailed(descriptor),
        }
    }

    pub(super) fn writable_data(&mut self) -> Option<&mut JsValue> {
        match self {
            Self::Value(value) => Some(value),
            Self::Detailed(descriptor) if descriptor.writable && !descriptor.is_accessor() => {
                Some(&mut descriptor.value)
            }
            Self::Detailed(_) => None,
        }
    }
}

/// An own-property query may only need a flag or the value. Keep both cases
/// borrowed until the caller explicitly asks for the complete descriptor.
#[derive(Clone, Copy)]
pub(super) enum PropertyRef<'a> {
    Value(&'a JsValue),
    Detailed(&'a PropertyDescriptor),
}

impl<'a> PropertyRef<'a> {
    pub(super) fn value(self) -> &'a JsValue {
        match self {
            Self::Value(value) => value,
            Self::Detailed(descriptor) => &descriptor.value,
        }
    }

    pub(super) fn detailed(self) -> Option<&'a PropertyDescriptor> {
        match self {
            Self::Value(_) => None,
            Self::Detailed(descriptor) => Some(descriptor),
        }
    }

    pub(super) fn is_accessor(self) -> bool {
        self.detailed().is_some_and(PropertyDescriptor::is_accessor)
    }

    pub(super) fn with_value(self, value: JsValue) -> PropertyDescriptor {
        match self {
            Self::Value(_) => PropertyDescriptor::data(value),
            Self::Detailed(property) => PropertyDescriptor { value, ..*property },
        }
    }
}
