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
        let mut out = String::with_capacity(self.estimate_json_size());
        self.write_json(&mut out);
        out
    }

    /// Estimate the serialized compact JSON byte length so callers can
    /// preallocate the output buffer in a single allocation.
    pub(crate) fn estimate_json_size(&self) -> usize {
        match self {
            Self::Null | Self::Boolean(true) => 4,
            Self::Boolean(false) => 5,
            Self::Int(_) => 8,
            Self::Float(_) => 12,
            Self::String(s) | Self::Enum(s) => s.len() + 2,
            Self::List(items) => {
                let mut total = 2 + items.len().saturating_sub(1);
                for item in items {
                    total += item.estimate_json_size();
                }
                total
            }
            Self::Object(map) => {
                let mut total = 2 + map.len().saturating_sub(1);
                for (k, v) in map {
                    total += k.len() + 3 + v.estimate_json_size();
                }
                total
            }
        }
    }

    /// Append this value as compact JSON into `out`.
    pub fn write_json(&self, out: &mut String) {
        use std::fmt::Write as _;

        match self {
            Self::Null => out.push_str("null"),
            Self::Boolean(true) => out.push_str("true"),
            Self::Boolean(false) => out.push_str("false"),
            Self::Int(i) => write_i64(*i, out),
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

/// Format an `i64` directly into `out` using a small stack buffer (avoiding `core::fmt` overhead).
#[allow(clippy::cast_possible_truncation)]
#[inline]
pub(crate) fn write_i64(n: i64, out: &mut String) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    let negative = n < 0;
    let mut v = n.unsigned_abs();
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    if negative {
        pos -= 1;
        buf[pos] = b'-';
    }
    // Safe UTF-8: every byte in `buf[pos..]` is ASCII ('-' or '0'..='9').
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

/// Format a `usize` directly into `out` using a small stack buffer.
#[allow(clippy::cast_possible_truncation)]
#[inline]
pub(crate) fn write_usize(mut v: usize, out: &mut String) {
    if v == 0 {
        out.push('0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

/// Write a JSON-escaped quoted string into `out`.
///
/// Scans raw UTF-8 bytes directly (valid UTF-8 multi-byte sequences have bytes
/// `>= 0x80`, so only ASCII bytes `< 0x20`, `"` and `\` need escaping).
#[inline]
pub(crate) fn write_json_string(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    out.push('"');
    let bytes = s.as_bytes();
    let mut last = 0;
    for (idx, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x0C => "\\f",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x00..=0x1F => {
                out.push_str(&s[last..idx]);
                let unicode_esc = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(b >> 4)],
                    HEX[usize::from(b & 0x0f)],
                ];
                if let Ok(esc_str) = std::str::from_utf8(&unicode_esc) {
                    out.push_str(esc_str);
                }
                last = idx + 1;
                continue;
            }
            _ => continue,
        };
        out.push_str(&s[last..idx]);
        out.push_str(esc);
        last = idx + 1;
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
