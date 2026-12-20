//! Core language values, errors, and source spans shared across the workspace.
//!
//! Mirrors spec ch. 6 (ECMAScript Data Types and Values) and hosts the shared
//! abstract operations (ch. 7) that every other crate depends on.

pub mod bigint;
pub mod convert;
pub mod error;
pub mod function;
pub mod handle;
pub mod heap;
pub mod host;
pub mod host_array;
pub mod inline_array;
pub mod job;
pub mod map;
pub mod number;
pub mod object;
pub mod ops;
pub mod promise;
pub mod property;
pub mod proxy;
pub mod span;
pub mod stack;
pub mod string;
pub mod symbol;
pub mod typed_array;
pub mod value;
pub mod value_slots;

pub use bigint::BigInt;
pub use error::{ErrorKind, JsError};
pub use function::Function;
pub use handle::Handle;
pub use inline_array::InlineArray;
pub use map::{Map, MapAttrs, canonical_empty_map};
pub use object::{JsObject, Property};
pub use property::{PropertyDescriptor, PropertyKey};
pub use span::{SourceLocation, Span};
pub use string::{AtomId, JsString, intern, intern_utf8, lookup, proto_atom};
pub use symbol::{Symbol, descriptive_string};
pub use value::{
    PAYLOAD_MASK, SMI_MASK, SMI_PREFIX, TAG_BIGINT, TAG_FUNCTION, TAG_MASK, TAG_OBJECT, TAG_PREFIX,
    TAG_SMI, TAG_STRING, TAG_SYMBOL, Value, type_of,
};
