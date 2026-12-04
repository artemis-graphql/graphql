//! Runtime GraphQL value representation and JSON serialization/parsing helpers.

use std::fmt;

use artemis_parser as ast;

use crate::map::OrderedMap;

/// A dynamically typed GraphQL runtime value (used for inputs, variables,
/// resolver return values, and execution responses).
#[derive(Debug, Clone)]
pub enum Value {
    /// GraphQL `null`.
    Null,
    /// GraphQL `Boolean`.
    Boolean(bool),
    /// GraphQL integer (built-in `Int` validates 32-bit signed range; `i64` also
    /// accommodates 64-bit custom scalar integers).
    Int(i64),
    /// GraphQL `Float` (finite IEEE-754 double).
    Float(f64),
    /// GraphQL `String` (also used for coerced `ID` and custom scalar strings).
    String(String),
    /// GraphQL enum value name.
    Enum(String),
    /// GraphQL list value.
    List(Vec<Value>),
    /// GraphQL object / input object / response map preserving field insertion order.
    Object(OrderedMap<String, Value>),
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::String(a), Self::String(b)) | (Self::Enum(a), Self::Enum(b)) => a == b,
            (Self::List(a), Self::List(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => a == b,
            _ => false,
        }
    }
}

impl Value {
    /// Construct an empty [`Value::Object`].
    pub const fn empty_object() -> Self {
        Self::Object(OrderedMap::new())
    }

    /// Construct a [`Value::Object`] from an iterator of `(key, value)` pairs.
    pub fn object<K: Into<String>>(iter: impl IntoIterator<Item = (K, Self)>) -> Self {
        Self::Object(iter.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    /// Return `true` if this value is [`Value::Null`].
    #[inline]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Return the boolean value if [`Value::Boolean`].
    #[inline]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Boolean(b) => Some(*b),
            _ => None,
        }
    }

    /// Return the integer value if [`Value::Int`].
    #[inline]
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    /// Return the 32-bit integer value if [`Value::Int`] and within `i32` bounds.
    #[inline]
    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Self::Int(i) => i32::try_from(*i).ok(),
            _ => None,
        }
    }

    /// Return a float value if [`Value::Float`] or [`Value::Int`].
    #[inline]
    #[allow(clippy::cast_precision_loss)]
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(f) => Some(*f),
            Self::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    /// Return the string slice if [`Value::String`] or [`Value::Enum`].
    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) | Self::Enum(s) => Some(s),
            _ => None,
        }
    }

    /// Return the slice of list elements if [`Value::List`].
    #[inline]
    pub fn as_list(&self) -> Option<&[Self]> {
        match self {
            Self::List(list) => Some(list),
            _ => None,
        }
    }

    /// Return the underlying [`OrderedMap`] if [`Value::Object`].
    #[inline]
    pub const fn as_object(&self) -> Option<&OrderedMap<String, Self>> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    /// Convert a constant AST [`ast::Value`] into a runtime [`Value`].
    ///
    /// Returns `None` if the AST value contains a variable reference or an
    /// out-of-range numeric literal.
    pub fn from_const_ast(ast_val: &ast::Value) -> Option<Self> {
        match &ast_val.kind {
            ast::ValueKind::Variable(_) => None,
            ast::ValueKind::Null => Some(Self::Null),
            ast::ValueKind::Boolean(b) => Some(Self::Boolean(*b)),
            ast::ValueKind::Int(s) => s.parse::<i64>().ok().map(Self::Int),
            ast::ValueKind::Float(s) => s
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(Self::Float),
            ast::ValueKind::String(s) => Some(Self::String(s.value.as_str().to_owned())),
            ast::ValueKind::Enum(name) => Some(Self::Enum(name.as_str().to_owned())),
            ast::ValueKind::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(Self::from_const_ast(item)?);
                }
                Some(Self::List(out))
            }
            ast::ValueKind::Object(fields) => {
                let mut map = OrderedMap::with_capacity(fields.len());
                for field in fields {
                    map.insert(
                        field.name.as_str().to_owned(),
                        Self::from_const_ast(&field.value)?,
                    );
                }
                Some(Self::Object(map))
            }
        }
    }

    /// Render this value as compact JSON text.
    pub fn to_json_string(&self) -> String {
        let mut out = String::with_capacity(64);
        self.write_json(&mut out);
        out
    }

    /// Append this value as compact JSON into `out`.
    pub fn write_json(&self, out: &mut String) {
        use std::fmt::Write as _;

        match self {
            Self::Null => out.push_str("null"),
            Self::Boolean(true) => out.push_str("true"),
            Self::Boolean(false) => out.push_str("false"),
            Self::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Self::Float(f) => {
                if f.is_finite() {
                    let _ = write!(out, "{f}");
                } else {
                    out.push_str("null");
                }
            }
            Self::String(s) | Self::Enum(s) => write_json_string(s, out),
            Self::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Object(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(k, out);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Boolean(b)
    }
}

impl From<i32> for Value {
    fn from(i: i32) -> Self {
        Self::Int(i64::from(i))
    }
}

impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Self::Int(i)
    }
}

impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Self::Float(f)
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::String(s.to_owned())
    }
}

impl<T: Into<Self>> From<Option<T>> for Value {
    fn from(opt: Option<T>) -> Self {
        match opt {
            Some(v) => v.into(),
            None => Self::Null,
        }
    }
}

impl<T: Into<Self>> From<Vec<T>> for Value {
    fn from(items: Vec<T>) -> Self {
        Self::List(items.into_iter().map(Into::into).collect())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_json_string())
    }
}

/// Write a JSON-escaped quoted string into `out`.
pub(crate) fn write_json_string(s: &str, out: &mut String) {
    use std::fmt::Write as _;

    out.push('"');
    let mut last = 0;
    for (idx, ch) in s.char_indices() {
        let escaped = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{0008}' => Some("\\b"),
            '\u{000C}' => Some("\\f"),
            '\n' => Some("\\n"),
            '\r' => Some("\\r"),
            '\t' => Some("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&s[last..idx]);
                let _ = write!(out, "\\u{:04x}", c as u32);
                last = idx + ch.len_utf8();
                continue;
            }
            _ => None,
        };
        if let Some(esc) = escaped {
            out.push_str(&s[last..idx]);
            out.push_str(esc);
            last = idx + ch.len_utf8();
        }
    }
    out.push_str(&s[last..]);
    out.push('"');
}

/// Format a runtime [`Value`] as a GraphQL literal string (used for introspection
/// `defaultValue` and diagnostic messages).
pub fn print_const_value(value: &Value) -> String {
    let mut out = String::new();
    write_const_value(value, &mut out);
    out
}

fn write_const_value(value: &Value, out: &mut String) {
    use std::fmt::Write as _;

    match value {
        Value::Null => out.push_str("null"),
        Value::Boolean(true) => out.push_str("true"),
        Value::Boolean(false) => out.push_str("false"),
        Value::Int(i) => {
            let _ = write!(out, "{i}");
        }
        Value::Float(f) => {
            let _ = write!(out, "{f}");
        }
        Value::String(s) => write_json_string(s, out),
        Value::Enum(e) => out.push_str(e),
        Value::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_const_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(k);
                out.push_str(": ");
                write_const_value(v, out);
            }
            out.push('}');
        }
    }
}
