//! GraphQL names to idiomatic Rust identifiers.
//!
//! | GraphQL | Rust | Function |
//! |---|---|---|
//! | `ProductVariant`, `user_profile`, `HTTPStatus` (types) | `ProductVariant`, `UserProfile`, `HttpStatus` | [`pascal_case`] |
//! | `IN_STOCK` (enum values) | `InStock` | [`pascal_case`] |
//! | `updatedAt`, `domain0List` (fields, arguments) | `updated_at`, `domain0_list` | [`snake_case`] |
//!
//! Identifiers that are Rust keywords are escaped ([`rust_field_ident`],
//! [`rust_type_ident`]), and a [`Namer`] gives names that collide after
//! conversion distinct, deterministic suffixes.

use std::collections::HashSet;

/// Rust keywords (strict, reserved and edition-specific, through the 2024
/// edition), which need a raw identifier (`r#type`) as a field or method
/// name.
const KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "try", "type",
    "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// Keywords that cannot be raw identifiers; they get a trailing `_`.
const NOT_RAW: &[&str] = &["self", "Self", "super", "crate"];

/// Is `word` a Rust keyword?
///
/// ```
/// assert!(artemis_codegenerator::naming::is_keyword("type"));
/// assert!(!artemis_codegenerator::naming::is_keyword("kind"));
/// ```
pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.contains(&word)
}

/// Split a GraphQL name into words: at underscores, at a lower-case letter
/// or digit followed by an upper-case letter, and before the last capital
/// of an acronym followed by a lower-case letter (`HTTPStatus` → `HTTP`,
/// `Status`). Leading underscores are returned separately.
fn words(name: &str) -> (usize, Vec<String>) {
    let leading = name.len() - name.trim_start_matches('_').len();
    let chars: Vec<char> = name[leading..].chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if c.is_uppercase() && !current.is_empty() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                words.push(std::mem::take(&mut current));
            }
        }
        current.push(c);
    }
    if !current.is_empty() {
        words.push(current);
    }
    (leading, words)
}

/// `UpperCamelCase` for types and enum variants.
///
/// ```
/// use artemis_codegenerator::naming::pascal_case;
/// assert_eq!(pascal_case("Product"), "Product");
/// assert_eq!(pascal_case("user_profile"), "UserProfile");
/// assert_eq!(pascal_case("IN_STOCK"), "InStock");
/// assert_eq!(pascal_case("HTTPStatus"), "HttpStatus");
/// assert_eq!(pascal_case("Domain0Entity"), "Domain0Entity");
/// ```
pub fn pascal_case(name: &str) -> String {
    let (_, words) = words(name);
    let mut out = String::with_capacity(name.len());
    for word in words {
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.extend(chars.flat_map(char::to_lowercase));
        }
    }
    if out.is_empty() {
        out.push_str("Value");
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'N');
    }
    out
}

/// `snake_case` for fields, arguments and methods. Leading underscores are
/// dropped (`_internal` becomes `internal`): in Rust they mark an unused
/// binding, and a [`Namer`] keeps the result distinct from an `internal`
/// field.
///
/// ```
/// use artemis_codegenerator::naming::snake_case;
/// assert_eq!(snake_case("updatedAt"), "updated_at");
/// assert_eq!(snake_case("domain0List"), "domain0_list");
/// assert_eq!(snake_case("HTTPStatus"), "http_status");
/// assert_eq!(snake_case("_internal"), "internal");
/// ```
pub fn snake_case(name: &str) -> String {
    let (_, words) = words(name);
    let mut out = String::with_capacity(name.len() + 4);
    for (i, word) in words.iter().enumerate() {
        if i > 0 {
            out.push('_');
        }
        out.extend(word.chars().flat_map(char::to_lowercase));
    }
    if out.is_empty() {
        "value".clone_into(&mut out);
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

/// A snake-case name as a usable field, argument or method identifier:
/// keywords become raw identifiers (`r#type`), and the keywords that
/// cannot be raw get a trailing underscore (`self_`).
///
/// ```
/// use artemis_codegenerator::naming::rust_field_ident;
/// assert_eq!(rust_field_ident("type"), "r#type");
/// assert_eq!(rust_field_ident("self"), "self_");
/// assert_eq!(rust_field_ident("name"), "name");
/// ```
pub fn rust_field_ident(snake: &str) -> String {
    if NOT_RAW.contains(&snake) {
        format!("{snake}_")
    } else if is_keyword(snake) {
        format!("r#{snake}")
    } else {
        snake.to_owned()
    }
}

/// A Pascal-case name as a usable type or variant identifier (`Self` is
/// the only keyword in Pascal case; it becomes `Self_`).
///
/// ```
/// use artemis_codegenerator::naming::rust_type_ident;
/// assert_eq!(rust_type_ident("Self"), "Self_");
/// assert_eq!(rust_type_ident("Product"), "Product");
/// ```
pub fn rust_type_ident(pascal: &str) -> String {
    if NOT_RAW.contains(&pascal) || is_keyword(pascal) {
        format!("{pascal}_")
    } else {
        pascal.to_owned()
    }
}

/// Hands out unique names within one namespace (a module's types, a
/// struct's fields, an enum's variants): a name already taken gets the
/// first free numeric suffix (`Product2`, `name_2`). Deterministic for a
/// deterministic claim order.
///
/// ```
/// use artemis_codegenerator::naming::Namer;
/// let mut types = Namer::pascal();
/// assert_eq!(types.claim("UserProfile"), "UserProfile");
/// assert_eq!(types.claim("UserProfile"), "UserProfile2");
/// let mut fields = Namer::snake();
/// assert_eq!(fields.claim("foo_bar"), "foo_bar");
/// assert_eq!(fields.claim("foo_bar"), "foo_bar_2");
/// ```
#[derive(Debug, Clone)]
pub struct Namer {
    taken: HashSet<String>,
    separator: &'static str,
}

impl Namer {
    /// A namer for `PascalCase` names (suffix `2`, `3`, ...).
    ///
    /// ```
    /// let mut types = artemis_codegenerator::naming::Namer::pascal();
    /// assert_eq!(types.claim("Product"), "Product");
    /// assert_eq!(types.claim("Product"), "Product2");
    /// ```
    pub fn pascal() -> Self {
        Self {
            taken: HashSet::new(),
            separator: "",
        }
    }

    /// A namer for `snake_case` names (suffix `_2`, `_3`, ...).
    ///
    /// ```
    /// let mut fields = artemis_codegenerator::naming::Namer::snake();
    /// assert_eq!(fields.claim("name"), "name");
    /// assert_eq!(fields.claim("name"), "name_2");
    /// ```
    pub fn snake() -> Self {
        Self {
            taken: HashSet::new(),
            separator: "_",
        }
    }

    /// Reserve `name` without returning it (for names the generated code
    /// uses itself).
    ///
    /// ```
    /// let mut types = artemis_codegenerator::naming::Namer::pascal();
    /// types.reserve("Resolvers");
    /// assert_eq!(types.claim("Resolvers"), "Resolvers2");
    /// ```
    pub fn reserve(&mut self, name: &str) {
        self.taken.insert(strip_raw(name).to_owned());
    }

    /// Is `name` taken?
    ///
    /// ```
    /// let mut fields = artemis_codegenerator::naming::Namer::snake();
    /// fields.claim("r#type");
    /// assert!(fields.is_taken("type"));
    /// assert!(!fields.is_taken("kind"));
    /// ```
    pub fn is_taken(&self, name: &str) -> bool {
        self.taken.contains(strip_raw(name))
    }

    /// Claim `name`, or the first free suffixed variant of it.
    ///
    /// ```
    /// let mut fields = artemis_codegenerator::naming::Namer::snake();
    /// assert_eq!(fields.claim("foo_bar"), "foo_bar");
    /// assert_eq!(fields.claim("foo_bar"), "foo_bar_2");
    /// assert_eq!(fields.claim("foo_bar"), "foo_bar_3");
    /// ```
    pub fn claim(&mut self, name: &str) -> String {
        let base = strip_raw(name);
        if self.taken.insert(base.to_owned()) {
            return name.to_owned();
        }
        let stem = base.trim_end_matches('_');
        for n in 2.. {
            let candidate = format!("{stem}{}{n}", self.separator);
            if self.taken.insert(candidate.clone()) {
                return candidate;
            }
        }
        unreachable!("an unbounded range always yields a free name")
    }
}

fn strip_raw(name: &str) -> &str {
    name.strip_prefix("r#").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_words() {
        assert_eq!(words("updatedAt").1, ["updated", "At"]);
        assert_eq!(words("HTTPStatusCode").1, ["HTTP", "Status", "Code"]);
        assert_eq!(words("IN_STOCK").1, ["IN", "STOCK"]);
        assert_eq!(words("__typename"), (2, vec!["typename".to_owned()]));
        assert_eq!(words("v2Api").1, ["v2", "Api"]);
        assert_eq!(words("utf8").1, ["utf8"]);
    }

    #[test]
    fn cases() {
        assert_eq!(pascal_case("JSON"), "Json");
        assert_eq!(pascal_case("_Any"), "Any");
        assert_eq!(pascal_case("_"), "Value");
        assert_eq!(pascal_case("_1st"), "N1st");
        assert_eq!(pascal_case("PageInfo"), "PageInfo");
        assert_eq!(snake_case("ID"), "id");
        assert_eq!(snake_case("_"), "value");
        assert_eq!(snake_case("URLValue"), "url_value");
        assert_eq!(snake_case("totalProductsCreated"), "total_products_created");
        assert_eq!(snake_case("_1st"), "_1st");
    }

    #[test]
    fn keywords() {
        for (graphql, rust) in [
            ("type", "r#type"),
            ("async", "r#async"),
            ("gen", "r#gen"),
            ("crate", "crate_"),
            ("super", "super_"),
            ("kind", "kind"),
        ] {
            assert_eq!(rust_field_ident(&snake_case(graphql)), rust, "{graphql}");
        }
        assert_eq!(rust_type_ident(&pascal_case("self")), "Self_");
    }

    #[test]
    fn namer_handles_raw_identifiers_and_suffixes() {
        let mut n = Namer::snake();
        assert_eq!(n.claim("r#type"), "r#type");
        assert!(n.is_taken("type"));
        assert_eq!(n.claim("type"), "type_2");
        n.reserve("x");
        assert_eq!(n.claim("x"), "x_2");
        assert_eq!(n.claim("x_2"), "x_2_2");
        let mut p = Namer::pascal();
        assert_eq!(p.claim("Self_"), "Self_");
        assert_eq!(p.claim("Self_"), "Self2");
    }
}
