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

static NULL_VALUE: Value = Value::Null;

/// Borrow a typed value from a GraphQL [`Value`] without allocating.
///
/// Mirrors [`FromValue`] for borrowed types (`&'a str`, `&'a Value`,
/// `&'a [Value]`, `&'a OrderedMap<String, Value>`, and `Option<T>` wrapping
/// any of them), used by [`input_field_ref`], [`crate::Ctx::parent_ref`] and
/// [`crate::Ctx::arg_ref`].
pub trait FromValueRef<'a>: Sized {
    /// Borrow `Self` from `value` (possibly `Value::Null`).
    fn from_value_ref(value: &'a Value) -> Result<Self, Error>;

    /// The value used when the argument or field is absent entirely
    /// (`None` means "absent is an error").
    fn absent() -> Option<Self> {
        None
    }
}

impl<'a> FromValueRef<'a> for &'a Value {
    #[inline]
    fn from_value_ref(value: &'a Value) -> Result<Self, Error> {
        Ok(value)
    }

    #[inline]
    fn absent() -> Option<Self> {
        Some(&NULL_VALUE)
    }
}

impl<'a> FromValueRef<'a> for &'a str {
    #[inline]
    fn from_value_ref(value: &'a Value) -> Result<Self, Error> {
        match value {
            Value::String(s) | Value::Enum(s) => Ok(s.as_str()),
            _ => Err(mismatch("String", value)),
        }
    }
}

impl<'a> FromValueRef<'a> for &'a [Value] {
    #[inline]
    fn from_value_ref(value: &'a Value) -> Result<Self, Error> {
        value.as_list().ok_or_else(|| mismatch("list", value))
    }
}

impl<'a> FromValueRef<'a> for &'a OrderedMap<String, Value> {
    #[inline]
    fn from_value_ref(value: &'a Value) -> Result<Self, Error> {
        value
            .as_object()
            .ok_or_else(|| mismatch("input object", value))
    }
}

impl<'a, T: FromValueRef<'a>> FromValueRef<'a> for Option<T> {
    #[inline]
    fn from_value_ref(value: &'a Value) -> Result<Self, Error> {
        if value.is_null() {
            Ok(None)
        } else {
            T::from_value_ref(value).map(Some)
        }
    }

    #[inline]
    fn absent() -> Option<Self> {
        Some(None)
    }
}

#[cold]
#[inline(never)]
fn field_error(type_name: &str, field: &str, e: &Error) -> Error {
    Error::new(format!("{type_name}.{field}: {e}")).with_code(codes::BAD_USER_INPUT)
}

#[cold]
#[inline(never)]
fn missing_field(type_name: &str, field: &str) -> Error {
    Error::new(format!("{type_name}.{field} is missing")).with_code(codes::BAD_USER_INPUT)
}

/// The fields of an input object value of type `type_name` (also used for
/// federation representations), or a `BAD_USER_INPUT` error naming the
/// type when `value` is not an object.
///
/// With [`input_field`] this is what a hand-written [`FromValue`] for an
/// input object looks like — and what `#[derive(InputObject)]` generates:
///
/// ```
/// use artemis_server::{Error, FromValue, Value, input_field, input_field_or_else, input_object};
///
/// struct Range {
///     from: i64,
///     to: Option<i64>,
///     step: i64,
/// }
///
/// impl FromValue for Range {
///     fn from_value(value: &Value) -> Result<Self, Error> {
///         let object = input_object(value, "Range")?;
///         Ok(Self {
///             from: input_field(object, "Range", "from")?,
///             to: input_field(object, "Range", "to")?,
///             step: input_field_or_else(object, "Range", "step", || 1)?,
///         })
///     }
/// }
///
/// let range = Range::from_value(&Value::object([("from", Value::Int(3))])).unwrap();
/// assert_eq!((range.from, range.to, range.step), (3, None, 1));
/// let err = Range::from_value(&Value::object([("to", Value::Int(3))])).err().unwrap();
/// assert_eq!(err.to_string(), "Range.from is missing");
/// ```
#[inline]
pub fn input_object<'a>(
    value: &'a Value,
    type_name: &str,
) -> Result<&'a OrderedMap<String, Value>, Error> {
    value
        .as_object()
        .ok_or_else(|| mismatch(&format!("input object {type_name}"), value))
}

/// Field `field` of an input object (see [`input_object`]) converted to
/// `T`. An absent field uses [`FromValue::absent`] (`None` for `Option`),
/// and is an error otherwise; conversion errors name `type_name.field`.
#[inline]
pub fn input_field<T: FromValue>(
    object: &OrderedMap<String, Value>,
    type_name: &str,
    field: &str,
) -> Result<T, Error> {
    match object.get(field) {
        Some(v) => T::from_value(v).map_err(|e| field_error(type_name, field, &e)),
        None => T::absent().ok_or_else(|| missing_field(type_name, field)),
    }
}

/// Like [`input_field`], borrowing `T` directly from `object` without
/// allocating (see [`FromValueRef`]).
///
/// ```
/// use artemis_server::{Value, input_field_ref, input_object};
///
/// let value = Value::object([("name", Value::from("Ada"))]);
/// let object = input_object(&value, "User").unwrap();
/// assert_eq!(input_field_ref::<&str>(object, "User", "name").unwrap(), "Ada");
/// assert_eq!(input_field_ref::<Option<&str>>(object, "User", "nick").unwrap(), None);
/// ```
#[inline]
pub fn input_field_ref<'a, T: FromValueRef<'a>>(
    object: &'a OrderedMap<String, Value>,
    type_name: &str,
    field: &str,
) -> Result<T, Error> {
    match object.get(field) {
        Some(v) => T::from_value_ref(v).map_err(|e| field_error(type_name, field, &e)),
        None => T::absent().ok_or_else(|| missing_field(type_name, field)),
    }
}

/// Like [`input_field`], with `absent` supplying the value of a field
/// that is not present (a Rust-side default).
#[inline]
pub fn input_field_or_else<T: FromValue>(
    object: &OrderedMap<String, Value>,
    type_name: &str,
    field: &str,
    absent: impl FnOnce() -> T,
) -> Result<T, Error> {
    match object.get(field) {
        Some(v) => T::from_value(v).map_err(|e| field_error(type_name, field, &e)),
        None => Ok(absent()),
    }
}

/// The name of an enum value of type `enum_type` (input coercion produces
/// [`Value::Enum`]; a [`Value::String`] is accepted too), or a
/// `BAD_USER_INPUT` error.
///
/// ```
/// use artemis_server::{Error, FromValue, IntoValue, Value, enum_value, unknown_enum_value};
///
/// enum Color { Red, Green }
///
/// impl FromValue for Color {
///     fn from_value(value: &Value) -> Result<Self, Error> {
///         match enum_value(value, "Color")? {
///             "RED" => Ok(Self::Red),
///             "GREEN" => Ok(Self::Green),
///             other => Err(unknown_enum_value("Color", other)),
///         }
///     }
/// }
///
/// impl IntoValue for Color {
///     fn into_value(self) -> Value {
///         Value::Enum(match self { Self::Red => "RED", Self::Green => "GREEN" }.to_owned())
///     }
/// }
///
/// assert!(matches!(Color::from_value(&Value::Enum("RED".into())), Ok(Color::Red)));
/// let err = Color::from_value(&Value::Enum("BLUE".into())).err().unwrap();
/// assert_eq!(err.to_string(), "\"BLUE\" is not a value of enum Color");
/// ```
#[inline]
pub fn enum_value<'a>(value: &'a Value, enum_type: &str) -> Result<&'a str, Error> {
    match value {
        Value::Enum(s) | Value::String(s) => Ok(s),
        _ => Err(mismatch(&format!("enum {enum_type}"), value)),
    }
}

/// The error for a name that is not a value of enum `enum_type`.
#[cold]
#[inline(never)]
pub fn unknown_enum_value(enum_type: &str, name: &str) -> Error {
    Error::new(format!("\"{name}\" is not a value of enum {enum_type}"))
        .with_code(codes::BAD_USER_INPUT)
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

    #[test]
    fn input_helpers() {
        let value = Value::object([("a", Value::Int(1)), ("b", Value::from("x"))]);
        let object = input_object(&value, "T").unwrap();
        assert_eq!(input_field::<i64>(object, "T", "a").unwrap(), 1);
        assert_eq!(input_field::<Option<i64>>(object, "T", "c").unwrap(), None);
        assert_eq!(input_field_or_else(object, "T", "c", || 7_i64).unwrap(), 7);
        assert_eq!(input_field_or_else(object, "T", "a", || 7_i64).unwrap(), 1);
        let err = input_field::<i64>(object, "T", "b").unwrap_err();
        assert_eq!(err.to_string(), "T.b: expected Int, found String");
        assert_eq!(
            input_field::<i64>(object, "T", "c")
                .unwrap_err()
                .to_string(),
            "T.c is missing"
        );
        let err = input_object(&Value::Int(1), "T").unwrap_err();
        assert_eq!(err.to_string(), "expected input object T, found Int");
        assert_eq!(enum_value(&Value::Enum("A".into()), "E").unwrap(), "A");
        assert_eq!(enum_value(&Value::from("A"), "E").unwrap(), "A");
        assert_eq!(
            enum_value(&Value::Int(1), "E").unwrap_err().to_string(),
            "expected enum E, found Int"
        );
    }

    #[test]
    fn borrowed_ref_helpers() {
        let value = Value::object([
            ("s", Value::from("hello")),
            ("e", Value::Enum("ACTIVE".into())),
            ("n", Value::Null),
            ("l", Value::List(vec![Value::Int(1)])),
            ("o", Value::object([("k", Value::Int(2))])),
        ]);
        let object = input_object(&value, "T").unwrap();
        assert_eq!(input_field_ref::<&str>(object, "T", "s").unwrap(), "hello");
        assert_eq!(input_field_ref::<&str>(object, "T", "e").unwrap(), "ACTIVE");
        assert_eq!(
            input_field_ref::<Option<&str>>(object, "T", "n").unwrap(),
            None
        );
        assert_eq!(
            input_field_ref::<Option<&str>>(object, "T", "absent").unwrap(),
            None
        );
        assert_eq!(
            input_field_ref::<&[Value]>(object, "T", "l").unwrap(),
            &[Value::Int(1)]
        );
        assert_eq!(
            input_field_ref::<&OrderedMap<String, Value>>(object, "T", "o")
                .unwrap()
                .get("k"),
            Some(&Value::Int(2))
        );
        assert_eq!(
            input_field_ref::<&Value>(object, "T", "absent").unwrap(),
            &Value::Null
        );
        assert_eq!(
            input_field_ref::<&str>(object, "T", "absent")
                .unwrap_err()
                .to_string(),
            "T.absent is missing"
        );
        assert_eq!(
            input_field_ref::<&str>(object, "T", "l")
                .unwrap_err()
                .to_string(),
            "T.l: expected String, found list"
        );
    }
}
