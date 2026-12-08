//! The GraphQL `ID` scalar newtype.

use std::borrow::Cow;
use std::fmt;
use std::ops::Deref;

use artemis_server::{
    AsFieldValue, Error, FromValue, IntoValue, ObjectField, TakeFieldValue, Value, codes,
};

use crate::registry::TypeRegistry;
use crate::types::{GraphQLType, InputType, OutputType};

/// A GraphQL `ID` scalar value.
///
/// Using `Id` in fields, arguments, or return types emits the built-in `ID`
/// GraphQL scalar instead of `String`. When reading from GraphQL inputs,
/// `Id` accepts both strings and integers (per GraphQL `ID` coercion).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Id(pub String);

impl Id {
    /// Wrap any string-like value as a GraphQL `ID`.
    #[inline]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Borrow the underlying string slice.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the wrapper and return the inner `String`.
    #[inline]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl Deref for Id {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for Id {
    #[inline]
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for Id {
    #[inline]
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for Id {
    #[inline]
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

impl From<&String> for Id {
    #[inline]
    fn from(s: &String) -> Self {
        Self(s.clone())
    }
}

impl From<Id> for String {
    #[inline]
    fn from(id: Id) -> Self {
        id.0
    }
}

impl From<i32> for Id {
    #[inline]
    fn from(v: i32) -> Self {
        Self(v.to_string())
    }
}

impl From<i64> for Id {
    #[inline]
    fn from(v: i64) -> Self {
        Self(v.to_string())
    }
}

impl From<u64> for Id {
    #[inline]
    fn from(v: u64) -> Self {
        Self(v.to_string())
    }
}

impl From<usize> for Id {
    #[inline]
    fn from(v: usize) -> Self {
        Self(v.to_string())
    }
}

impl PartialEq<str> for Id {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for Id {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for Id {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl FromValue for Id {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        match value {
            Value::String(s) => Ok(Self(s.clone())),
            Value::Int(i) => Ok(Self(i.to_string())),
            _ => Err(Error::new("expected ID").with_code(codes::BAD_USER_INPUT)),
        }
    }
}

impl IntoValue for Id {
    #[inline]
    fn into_value(self) -> Value {
        Value::String(self.0)
    }
}

impl AsFieldValue for Id {
    #[inline]
    fn as_field_value(&self) -> ObjectField<'_> {
        ObjectField::Str(self.0.as_str())
    }
}

impl TakeFieldValue for Id {
    #[inline]
    fn take_field_value(&mut self) -> Value {
        Value::String(std::mem::take(&mut self.0))
    }
}

impl GraphQLType for Id {
    fn type_name() -> Cow<'static, str> {
        Cow::Borrowed("ID")
    }

    fn register(_registry: &mut TypeRegistry) {}
}

impl OutputType for Id {}

impl InputType for Id {}
