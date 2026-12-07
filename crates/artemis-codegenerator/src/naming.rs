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

/// Keywords that cannot be raw identifiers; they get a trailing `_`.
const NOT_RAW: &[&str] = &["self", "Self", "super", "crate"];

/// Is `word` a Rust keyword?
///
/// ```
/// assert!(artemis_codegenerator::naming::is_keyword("type"));
/// assert!(!artemis_codegenerator::naming::is_keyword("kind"));
/// ```
pub fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "abstract"
            | "as"
            | "async"
            | "await"
            | "become"
            | "box"
            | "break"
            | "const"
            | "continue"
            | "crate"
            | "do"
            | "dyn"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "final"
            | "fn"
            | "for"
            | "gen"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "macro"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "override"
            | "priv"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "try"
            | "type"
            | "typeof"
            | "unsafe"
            | "unsized"
            | "use"
            | "virtual"
            | "where"
            | "while"
            | "yield"
    )
}

/// Call `emit` for each word of `name` without intermediate allocations:
/// splits at underscores, at a lower-case letter or digit followed by an
/// upper-case letter, and before the last capital of an acronym followed
/// by a lower-case letter (`HTTPStatus` → `HTTP`, `Status`).
fn for_each_word(name: &str, mut emit: impl FnMut(&str)) {
    let rest = name.trim_start_matches('_');
    if rest.is_ascii() {
        let bytes = rest.as_bytes();
        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'_' {
                if start < i {
                    emit(&rest[start..i]);
                }
                i += 1;
                start = i;
                continue;
            }
            if b.is_ascii_uppercase() && start < i {
                let prev = bytes[i - 1];
                let next_lower = bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase);
                if prev.is_ascii_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_ascii_uppercase() && next_lower)
                {
                    emit(&rest[start..i]);
                    start = i;
                }
            }
            i += 1;
        }
        if start < bytes.len() {
            emit(&rest[start..]);
        }
        return;
    }
    let chars: Vec<(usize, char)> = rest.char_indices().collect();
    let mut start = 0;
    for (idx, &(byte_pos, c)) in chars.iter().enumerate() {
        if c == '_' {
            if start < byte_pos {
                emit(&rest[start..byte_pos]);
            }
            start = byte_pos + c.len_utf8();
            continue;
        }
        if c.is_uppercase() && start < byte_pos {
            let prev = chars[idx - 1].1;
            let next_lower = chars.get(idx + 1).is_some_and(|&(_, n)| n.is_lowercase());
            if prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower) {
                emit(&rest[start..byte_pos]);
                start = byte_pos;
            }
        }
    }
    if start < rest.len() {
        emit(&rest[start..]);
    }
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
    let mut out = String::with_capacity(name.len());
    for_each_word(name, |word| {
        if word.is_ascii() {
            let bytes = word.as_bytes();
            if let Some((&first, tail)) = bytes.split_first() {
                out.push(first.to_ascii_uppercase() as char);
                for &b in tail {
                    out.push(b.to_ascii_lowercase() as char);
                }
            }
        } else {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.extend(chars.flat_map(char::to_lowercase));
            }
        }
    });
    if out.is_empty() {
        out.push_str("Value");
    } else if out.as_bytes()[0].is_ascii_digit() {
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
    let mut out = String::with_capacity(name.len() + 4);
    for_each_word(name, |word| {
        if !out.is_empty() {
            out.push('_');
        }
        if word.is_ascii() {
            for &b in word.as_bytes() {
                out.push(b.to_ascii_lowercase() as char);
            }
        } else {
            out.extend(word.chars().flat_map(char::to_lowercase));
        }
    });
    if out.is_empty() {
        "value".clone_into(&mut out);
    } else if out.as_bytes()[0].is_ascii_digit() {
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

/// A schema type to name: its generated `UpperCamelCase` name and its
/// `Config::rename_type` name, if any.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TypeName<'a> {
    pub(crate) generated: &'a str,
    pub(crate) rename: Option<&'a str>,
}

/// Why a rename cannot be used, with the index of the other type involved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RenameConflict {
    /// A Rust keyword (`type`, `Self`, ...).
    Keyword,
    /// The name of an item the generator always emits (`Resolvers`,
    /// `ResolverFuture`).
    Reserved,
    /// Another type's rename.
    Rename(usize),
    /// The generated name of a type that is not renamed.
    Generated(usize),
}

/// Name every schema type, `types` in GraphQL-name order, with `namer`
/// holding the reserved names (see `spec/Naming.tla`).
///
/// The names the user chose are decided first, so that neither whether a
/// configuration is accepted nor any chosen name depends on how GraphQL
/// names happen to sort: a rename that is a keyword, a reserved name,
/// another type's rename or the generated name of a type that is not
/// renamed is a conflict. Then the renames are claimed, and the other
/// types claim their generated names in order, a name that is taken getting
/// a numeric suffix ([`Namer::claim`]).
pub(crate) fn decide_type_names(
    namer: &mut Namer,
    types: &[TypeName<'_>],
) -> Result<Vec<String>, Vec<(usize, RenameConflict)>> {
    let want = |j: usize| types[j].rename.unwrap_or(types[j].generated);
    let mut conflicts = Vec::new();
    for (i, t) in types.iter().enumerate() {
        let Some(rename) = t.rename else {
            continue;
        };
        if is_keyword(rename) {
            conflicts.push((i, RenameConflict::Keyword));
        } else if namer.is_taken(rename) {
            conflicts.push((i, RenameConflict::Reserved));
        } else if let Some(j) = (0..types.len()).find(|&j| j != i && want(j) == rename) {
            conflicts.push((
                i,
                if types[j].rename.is_some() {
                    RenameConflict::Rename(j)
                } else {
                    RenameConflict::Generated(j)
                },
            ));
        }
    }
    if !conflicts.is_empty() {
        return Err(conflicts);
    }
    for rename in types.iter().filter_map(|t| t.rename) {
        namer.reserve(rename);
    }
    Ok(types
        .iter()
        .map(|t| match t.rename {
            Some(rename) => rename.to_owned(),
            None => namer.claim(t.generated),
        })
        .collect())
}
