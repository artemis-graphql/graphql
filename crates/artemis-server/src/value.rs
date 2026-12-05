//! Conversions between Rust types and GraphQL [`Value`]s for resolver
//! arguments ([`FromValue`]) and results ([`IntoValue`]).
//!
//! Implement these for your own types to return them from resolvers and
//! read them from arguments; `artemis-codegenerator` will generate them.

use artemis_core::{OrderedMap, Value};

use crate::error::{Error, codes};

/// Read a Rust value from a coerced GraphQL input value.
///
/// Arguments reaching a resolver are already coerced against the schema, so
/// a conversion only fails when the Rust type does not match the schema
/// type — a programming error, reported as `BAD_USER_INPUT` with the
/// expected type.
pub trait FromValue: Sized {
    /// Convert `value` (possibly `Value::Null`).
    fn from_value(value: &Value) -> Result<Self, Error>;

    /// The value used when the argument or field is absent entirely
    /// (`None` means "absent is an error").
    fn absent() -> Option<Self> {
        None
    }
}

#[cold]
#[inline(never)]
fn mismatch(expected: &str, value: &Value) -> Error {
    let got = match value {
        Value::Null => "null",
        Value::Boolean(_) => "Boolean",
        Value::Int(_) => "Int",
        Value::Float(_) => "Float",
        Value::String(_) => "String",
        Value::Enum(_) => "enum value",
        Value::List(_) => "list",
        Value::Object(_) => "object",
    };
    Error::new(format!("expected {expected}, found {got}")).with_code(codes::BAD_USER_INPUT)
}

impl FromValue for Value {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        Ok(value.clone())
    }

    #[inline]
    fn absent() -> Option<Self> {
        Some(Self::Null)
    }
}

impl FromValue for bool {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value.as_bool().ok_or_else(|| mismatch("Boolean", value))
    }
}

impl FromValue for i64 {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value.as_i64().ok_or_else(|| mismatch("Int", value))
    }
}

impl FromValue for i32 {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value
            .as_i32()
            .ok_or_else(|| mismatch("Int (32-bit)", value))
    }
}

impl FromValue for u64 {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value
            .as_i64()
            .and_then(|i| u64::try_from(i).ok())
            .ok_or_else(|| mismatch("non-negative Int", value))
    }
}

impl FromValue for usize {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value
            .as_i64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(|| mismatch("non-negative Int", value))
    }
}

impl FromValue for f64 {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value.as_f64().ok_or_else(|| mismatch("Float", value))
    }
}

impl FromValue for String {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::String(s) | Value::Enum(s) => Ok(s.clone()),
            _ => Err(mismatch("String", value)),
        }
    }
}

impl<T: FromValue> FromValue for Option<T> {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        if value.is_null() {
            Ok(None)
        } else {
            T::from_value(value).map(Some)
        }
    }

    #[inline]
    fn absent() -> Option<Self> {
        Some(None)
    }
}

impl<T: FromValue> FromValue for Vec<T> {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::List(items) => items.iter().map(T::from_value).collect(),
            // Input coercion wraps single values into lists already; accept
            // a bare value for resolvers called outside the executor.
            Value::Null => Err(mismatch("list", value)),
            other => Ok(vec![T::from_value(other)?]),
        }
    }
}

impl FromValue for OrderedMap<String, Value> {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        value
            .as_object()
            .cloned()
            .ok_or_else(|| mismatch("input object", value))
    }
}

/// Convert a resolver result into a GraphQL [`Value`].
pub trait IntoValue {
    /// Convert `self`.
    fn into_value(self) -> Value;
}

impl IntoValue for Value {
    #[inline]
    fn into_value(self) -> Value {
        self
    }
}

impl IntoValue for () {
    #[inline]
    fn into_value(self) -> Value {
        Value::Null
    }
}

impl IntoValue for bool {
    #[inline]
    fn into_value(self) -> Value {
        Value::Boolean(self)
    }
}

impl IntoValue for i32 {
    #[inline]
    fn into_value(self) -> Value {
        Value::Int(i64::from(self))
    }
}

impl IntoValue for i64 {
    #[inline]
    fn into_value(self) -> Value {
        Value::Int(self)
    }
}

impl IntoValue for u32 {
    #[inline]
    fn into_value(self) -> Value {
        Value::Int(i64::from(self))
    }
}

/// Values above `i64::MAX` saturate (and then fail `Int` range checks).
impl IntoValue for u64 {
    #[inline]
    fn into_value(self) -> Value {
        Value::Int(i64::try_from(self).unwrap_or(i64::MAX))
    }
}

/// Values above `i64::MAX` saturate (and then fail `Int` range checks).
impl IntoValue for usize {
    #[inline]
    fn into_value(self) -> Value {
        Value::Int(i64::try_from(self).unwrap_or(i64::MAX))
    }
}

impl IntoValue for f64 {
    #[inline]
    fn into_value(self) -> Value {
        Value::Float(self)
    }
}

impl IntoValue for String {
    #[inline]
    fn into_value(self) -> Value {
        Value::String(self)
    }
}

impl IntoValue for &str {
    #[inline]
    fn into_value(self) -> Value {
        Value::String(self.to_owned())
    }
}

impl<T: IntoValue> IntoValue for Option<T> {
    #[inline]
    fn into_value(self) -> Value {
        self.map_or(Value::Null, IntoValue::into_value)
    }
}

impl<T: IntoValue> IntoValue for Vec<T> {
    #[inline]
    fn into_value(self) -> Value {
        Value::List(self.into_iter().map(IntoValue::into_value).collect())
    }
}

impl IntoValue for OrderedMap<String, Value> {
    #[inline]
    fn into_value(self) -> Value {
        Value::Object(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        assert_eq!(i64::from_value(&Value::Int(3)).unwrap(), 3);
        assert_eq!(
            Option::<String>::from_value(&Value::Null).unwrap(),
            None::<String>
        );
        assert_eq!(
            Vec::<i32>::from_value(&Value::List(vec![Value::Int(1), Value::Int(2)])).unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            vec![Some("a"), None].into_value(),
            Value::List(vec![Value::from("a"), Value::Null])
        );
        let err = i64::from_value(&Value::from("x")).unwrap_err();
        assert_eq!(err.to_string(), "expected Int, found String");
        assert!(u64::from_value(&Value::Int(-1)).is_err());
    }
}
