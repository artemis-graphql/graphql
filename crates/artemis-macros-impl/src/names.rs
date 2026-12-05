//! Name mapping between Rust identifiers and GraphQL names, and "did you
//! mean" suggestions for diagnostics.
//!
//! Defaults follow the conventions of both languages:
//!
//! | Rust | GraphQL | Function |
//! |---|---|---|
//! | `fn updated_since` / `updated_since: i64` | `updatedSince` (field, argument, input field) | [`to_camel_case`] |
//! | `enum Status { InStock }` | `IN_STOCK` (enum value) | [`to_screaming_snake_case`] |
//!
//! Every name can be overridden with an attribute, and derives accept a
//! `rename_all` rule ([`RenameRule`]).

/// A `rename_all` rule for derives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameRule {
    /// `fooBar` (the default for fields).
    CamelCase,
    /// `FooBar`.
    PascalCase,
    /// `foo_bar`.
    SnakeCase,
    /// `FOO_BAR` (the default for enum values).
    ScreamingSnakeCase,
    /// `foobar`.
    LowerCase,
    /// `FOOBAR`.
    UpperCase,
    /// The Rust name unchanged (minus a raw-identifier `r#`).
    Verbatim,
}

impl RenameRule {
    /// Every rule with its `rename_all = "..."` spelling.
    pub const ALL: [(&'static str, Self); 7] = [
        ("camelCase", Self::CamelCase),
        ("PascalCase", Self::PascalCase),
        ("snake_case", Self::SnakeCase),
        ("SCREAMING_SNAKE_CASE", Self::ScreamingSnakeCase),
        ("lowercase", Self::LowerCase),
        ("UPPERCASE", Self::UpperCase),
        ("verbatim", Self::Verbatim),
    ];

    /// Parse a `rename_all` value.
    ///
    /// ```
    /// use artemis_macros_impl::names::RenameRule;
    /// assert_eq!(RenameRule::parse("camelCase"), Some(RenameRule::CamelCase));
    /// assert_eq!(RenameRule::parse("kebab-case"), None);
    /// ```
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == s).map(|(_, r)| *r)
    }

    /// Apply the rule to a Rust identifier.
    ///
    /// ```
    /// use artemis_macros_impl::names::RenameRule;
    /// assert_eq!(RenameRule::PascalCase.apply("updated_at"), "UpdatedAt");
    /// assert_eq!(RenameRule::SnakeCase.apply("InStock"), "in_stock");
    /// ```
    pub fn apply(self, ident: &str) -> String {
        let ident = strip_raw(ident);
        if self == Self::Verbatim {
            return ident.to_owned();
        }
        if ident.is_ascii() {
            return apply_ascii(self, ident);
        }
        match self {
            Self::Verbatim => unreachable!(),
            Self::LowerCase => words(ident).concat().to_lowercase(),
            Self::UpperCase => words(ident).concat().to_uppercase(),
            Self::SnakeCase => join(ident, "_", str::to_lowercase),
            Self::ScreamingSnakeCase => join(ident, "_", str::to_uppercase),
            Self::PascalCase => words(ident).iter().map(|w| capitalize(w)).collect(),
            Self::CamelCase => {
                let (prefix, rest) = split_leading_underscores(ident);
                let mut out = prefix.to_owned();
                for (i, w) in words(rest).iter().enumerate() {
                    if i == 0 {
                        out.push_str(&w.to_lowercase());
                    } else {
                        out.push_str(&capitalize(w));
                    }
                }
                out
            }
        }
    }
}

/// Single-pass ASCII fast path for [`RenameRule::apply`] (one allocation,
/// no intermediate word or char vectors).
fn apply_ascii(rule: RenameRule, ident: &str) -> String {
    let bytes = ident.as_bytes();
    let leading = bytes.iter().take_while(|&&b| b == b'_').count();
    let keep_leading = matches!(
        rule,
        RenameRule::CamelCase | RenameRule::SnakeCase | RenameRule::ScreamingSnakeCase
    );
    // Common case for camelCase: already lowercase ASCII with no inner `_`.
    if rule == RenameRule::CamelCase
        && !bytes[leading..]
            .iter()
            .any(|&b| b == b'_' || b.is_ascii_uppercase())
    {
        return ident.to_owned();
    }
    let extra = if matches!(rule, RenameRule::SnakeCase | RenameRule::ScreamingSnakeCase) {
        4
    } else {
        0
    };
    let mut out = String::with_capacity(ident.len() + extra);
    if keep_leading && leading > 0 {
        out.push_str(&ident[..leading]);
    }
    let mut word_idx = 0usize;
    let rest = &bytes[leading..];
    let mut i = 0;
    while i < rest.len() {
        while i < rest.len() && rest[i] == b'_' {
            i += 1;
        }
        if i >= rest.len() {
            break;
        }
        let part_start = i;
        while i < rest.len() && rest[i] != b'_' {
            i += 1;
        }
        let part = &rest[part_start..i];
        let mut start = 0;
        for j in 1..part.len() {
            let b = part[j];
            let prev = part[j - 1];
            let next_lower = part.get(j + 1).is_some_and(u8::is_ascii_lowercase);
            let boundary = b.is_ascii_uppercase()
                && (prev.is_ascii_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_ascii_uppercase() && next_lower));
            if boundary {
                push_ascii_word(&mut out, rule, word_idx, &part[start..j]);
                word_idx += 1;
                start = j;
            }
        }
        push_ascii_word(&mut out, rule, word_idx, &part[start..]);
        word_idx += 1;
    }
    out
}

fn push_ascii_word(out: &mut String, rule: RenameRule, word_idx: usize, word: &[u8]) {
    if word.is_empty() {
        return;
    }
    match rule {
        RenameRule::LowerCase => {
            for &b in word {
                out.push(b.to_ascii_lowercase() as char);
            }
        }
        RenameRule::UpperCase => {
            for &b in word {
                out.push(b.to_ascii_uppercase() as char);
            }
        }
        RenameRule::SnakeCase => {
            if word_idx > 0 {
                out.push('_');
            }
            for &b in word {
                out.push(b.to_ascii_lowercase() as char);
            }
        }
        RenameRule::ScreamingSnakeCase => {
            if word_idx > 0 {
                out.push('_');
            }
            for &b in word {
                out.push(b.to_ascii_uppercase() as char);
            }
        }
        RenameRule::PascalCase => {
            out.push(word[0].to_ascii_uppercase() as char);
            for &b in &word[1..] {
                out.push(b.to_ascii_lowercase() as char);
            }
        }
        RenameRule::CamelCase => {
            if word_idx == 0 {
                for &b in word {
                    out.push(b.to_ascii_lowercase() as char);
                }
            } else {
                out.push(word[0].to_ascii_uppercase() as char);
                for &b in &word[1..] {
                    out.push(b.to_ascii_lowercase() as char);
                }
            }
        }
        RenameRule::Verbatim => unreachable!(),
    }
}

/// Strip a raw-identifier prefix (`r#type` → `type`).
pub fn strip_raw(ident: &str) -> &str {
    ident.strip_prefix("r#").unwrap_or(ident)
}

fn split_leading_underscores(s: &str) -> (&str, &str) {
    let n = s.len() - s.trim_start_matches('_').len();
    s.split_at(n)
}

fn join(ident: &str, sep: &str, case: fn(&str) -> String) -> String {
    let (prefix, rest) = split_leading_underscores(ident);
    let mut out = prefix.to_owned();
    for (i, w) in words(rest).iter().enumerate() {
        if i > 0 {
            out.push_str(sep);
        }
        out.push_str(&case(w));
    }
    out
}

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// Split an identifier into words at underscores and case boundaries
/// (`HTTPServer2Go` → `HTTP`, `Server2`, `Go`).
fn words(ident: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for part in ident.split('_').filter(|p| !p.is_empty()) {
        let chars: Vec<(usize, char)> = part.char_indices().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let (idx, c) = chars[i];
            let prev = chars[i - 1].1;
            let next_lower = chars.get(i + 1).is_some_and(|(_, n)| n.is_lowercase());
            let boundary = c.is_uppercase()
                && (prev.is_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_uppercase() && next_lower));
            if boundary {
                out.push(&part[start..idx]);
                start = idx;
            }
        }
        out.push(&part[start..]);
    }
    out
}

/// The default GraphQL name of a Rust field, function or parameter:
/// `snake_case` → `camelCase`.
///
/// ```
/// use artemis_macros_impl::names::to_camel_case;
/// assert_eq!(to_camel_case("updated_since"), "updatedSince");
/// assert_eq!(to_camel_case("sku"), "sku");
/// assert_eq!(to_camel_case("r#type"), "type");
/// assert_eq!(to_camel_case("first_10_items"), "first10Items");
/// ```
pub fn to_camel_case(ident: &str) -> String {
    RenameRule::CamelCase.apply(ident)
}

/// The default GraphQL name of a Rust enum variant: `PascalCase` →
/// `SCREAMING_SNAKE_CASE`.
///
/// ```
/// use artemis_macros_impl::names::to_screaming_snake_case;
/// assert_eq!(to_screaming_snake_case("InStock"), "IN_STOCK");
/// assert_eq!(to_screaming_snake_case("HTTPError"), "HTTP_ERROR");
/// assert_eq!(to_screaming_snake_case("V2"), "V2");
/// ```
pub fn to_screaming_snake_case(ident: &str) -> String {
    RenameRule::ScreamingSnakeCase.apply(ident)
}

/// The candidate closest to `name` (edit distance, case-insensitive), if
/// one is close enough to be a plausible typo.
///
/// ```
/// use artemis_macros_impl::names::suggest;
/// assert_eq!(suggest("prodcut", ["product", "products", "me"]), Some("product"));
/// assert_eq!(suggest("updated_since", ["updatedSince"]), Some("updatedSince"));
/// assert_eq!(suggest("xyz", ["product"]), None);
/// ```
pub fn suggest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let target = normalize(name);
    let limit = (target.chars().count() / 3).max(2);
    candidates
        .into_iter()
        .map(|c| (distance(&target, &normalize(c)), c))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// " (did you mean `x`?)" or "".
pub(crate) fn did_you_mean<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> String {
    suggest(name, candidates).map_or_else(String::new, |s| format!(" (did you mean `{s}`?)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camel_case() {
        for (rust, gql) in [
            ("sku", "sku"),
            ("updated_since", "updatedSince"),
            ("a_b_c", "aBC"),
            ("already_camelCase", "alreadyCamelCase"),
            ("fooBar", "fooBar"),
            ("_private", "_private"),
            ("__typename", "__typename"),
            ("r#type", "type"),
            ("x2_y", "x2Y"),
            ("double__underscore", "doubleUnderscore"),
            ("trailing_", "trailing"),
            ("id", "id"),
            ("http_url", "httpUrl"),
        ] {
            assert_eq!(to_camel_case(rust), gql, "{rust}");
        }
    }

    #[test]
    fn screaming_snake_case() {
        for (rust, gql) in [
            ("Red", "RED"),
            ("InStock", "IN_STOCK"),
            ("HTTPError", "HTTP_ERROR"),
            ("IOError2", "IO_ERROR2"),
            ("V2", "V2"),
            ("Already_Snake", "ALREADY_SNAKE"),
            ("ABC", "ABC"),
            ("r#Type", "TYPE"),
        ] {
            assert_eq!(to_screaming_snake_case(rust), gql, "{rust}");
        }
    }

    #[test]
    fn rename_rules() {
        assert_eq!(RenameRule::PascalCase.apply("in_stock"), "InStock");
        assert_eq!(RenameRule::SnakeCase.apply("HTTPError"), "http_error");
        assert_eq!(RenameRule::LowerCase.apply("InStock"), "instock");
        assert_eq!(RenameRule::UpperCase.apply("in_stock"), "INSTOCK");
        assert_eq!(RenameRule::Verbatim.apply("In_stock"), "In_stock");
        assert_eq!(RenameRule::CamelCase.apply("InStock"), "inStock");
        for (name, rule) in RenameRule::ALL {
            assert_eq!(RenameRule::parse(name), Some(rule));
        }
        // Verify the ASCII fast path matches the general Unicode path on every rule.
        for sample in [
            "sku",
            "updated_since",
            "a_b_c",
            "already_camelCase",
            "fooBar",
            "_private",
            "__typename",
            "_",
            "r#type",
            "r#Type",
            "x2_y",
            "double__underscore",
            "trailing_",
            "HTTPServer2Go",
            "IOError2",
            "V2",
            "Already_Snake",
            "ABC",
            "Red",
            "InStock",
        ] {
            let stripped = strip_raw(sample);
            for (_, rule) in RenameRule::ALL {
                let got = rule.apply(sample);
                let unicode = match rule {
                    RenameRule::Verbatim => stripped.to_owned(),
                    RenameRule::LowerCase => words(stripped).concat().to_lowercase(),
                    RenameRule::UpperCase => words(stripped).concat().to_uppercase(),
                    RenameRule::SnakeCase => join(stripped, "_", str::to_lowercase),
                    RenameRule::ScreamingSnakeCase => join(stripped, "_", str::to_uppercase),
                    RenameRule::PascalCase => {
                        words(stripped).iter().map(|w| capitalize(w)).collect()
                    }
                    RenameRule::CamelCase => {
                        let (prefix, rest) = split_leading_underscores(stripped);
                        let mut out = prefix.to_owned();
                        for (i, w) in words(rest).iter().enumerate() {
                            if i == 0 {
                                out.push_str(&w.to_lowercase());
                            } else {
                                out.push_str(&capitalize(w));
                            }
                        }
                        out
                    }
                };
                assert_eq!(got, unicode, "{rule:?}({sample:?})");
            }
        }
    }

    #[test]
    fn suggestions() {
        assert_eq!(suggest("Prodct", ["Product", "Query"]), Some("Product"));
        assert_eq!(
            suggest("warehose", ["warehouse", "name"]),
            Some("warehouse")
        );
        assert_eq!(suggest("a", ["b"]), Some("b"));
        assert_eq!(suggest("completely", ["different"]), None);
        assert_eq!(did_you_mean("nmae", ["name"]), " (did you mean `name`?)");
        assert_eq!(did_you_mean("zzzz", ["name"]), "");
    }
}
