//! Regression tests for the bugs the models in `spec/` found (see
//! `spec/README.md`). Each fails on PR #26's code.

use std::path::{Path, PathBuf};

use artemis_codegenerator::{CodegenError, Config, Generator};

const SDL: &str = "type Query { apple: Apple banana: Banana }\n\
                   type Apple { x: Int }\n\
                   type Banana { y: Int }\n";

fn render(config: Config) -> Result<String, CodegenError> {
    Generator::new()
        .schema_str("s.graphql", SDL)
        .config(config)
        .render()
}

fn messages(err: &CodegenError) -> Vec<String> {
    err.diagnostics.iter().map(|d| d.message.clone()).collect()
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("implicit_states")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------------
// Naming (spec/Naming.tla)
// ---------------------------------------------------------------------------

/// `OrderIndependent`, `NoSilentSuffixFromRename`: renaming `Apple` to
/// `Banana` silently renamed the schema's `Banana` to `Banana2`, while
/// renaming `Banana` to `Apple` was an error — only because `Apple` sorts
/// before `Banana`. Both are errors now.
#[test]
fn a_rename_onto_another_types_name_is_an_error_in_either_direction() {
    for (from, to) in [("Apple", "Banana"), ("Banana", "Apple")] {
        let err = render(Config::new().rename_type(from, to)).unwrap_err();
        assert_eq!(
            messages(&err),
            [format!(
                "rename_type(\"{from}\", \"{to}\"): `{to}` is the generated name of type `{to}`"
            )],
            "{from} -> {to}"
        );
        assert_eq!(
            err.diagnostics[0].help.as_deref(),
            Some(format!("choose another name, or rename `{to}` too").as_str())
        );
    }
    // Renaming both is fine, in either order.
    let code = render(
        Config::new()
            .rename_type("Apple", "Banana")
            .rename_type("Banana", "Cherry"),
    )
    .unwrap();
    let after = |item: &str| &code[code.find(item).unwrap()..];
    assert!(after("pub struct Banana {").contains("pub x: Option<i32>,"));
    assert!(after("pub struct Cherry {").contains("pub y: Option<i32>,"));
    assert!(code.contains("/// The GraphQL object type `Apple`.\n    #[derive(Debug, Clone, PartialEq)]\n    pub struct Banana {"));
    assert!(!code.contains("Banana2"));
}

/// `Distinct`: two renames to one name.
#[test]
fn two_renames_to_one_name_are_an_error() {
    let err = render(
        Config::new()
            .rename_type("Apple", "Fruit")
            .rename_type("Banana", "Fruit"),
    )
    .unwrap_err();
    assert_eq!(
        messages(&err),
        [
            "rename_type(\"Apple\", \"Fruit\"): `rename_type(\"Banana\", \"Fruit\")` gives another type the same name",
            "rename_type(\"Banana\", \"Fruit\"): `rename_type(\"Apple\", \"Fruit\")` gives another type the same name",
        ]
    );
}

/// `ValidIdent`: a keyword was accepted and generated `pub struct type`.
#[test]
fn a_rename_to_a_keyword_is_an_error() {
    for keyword in ["type", "Self", "crate"] {
        let err = render(Config::new().rename_type("Apple", keyword)).unwrap_err();
        assert_eq!(
            messages(&err),
            [format!(
                "rename_type(\"Apple\", \"{keyword}\"): `{keyword}` is a Rust keyword"
            )]
        );
    }
}

// ---------------------------------------------------------------------------
// Options (spec/Options.tla)
// ---------------------------------------------------------------------------

/// `NoOptionIgnored`: `type_attribute` was never validated, so a typo or a
/// type without a generated item dropped the attribute silently.
#[test]
fn a_type_attribute_that_cannot_apply_is_an_error() {
    let err = render(Config::new().type_attribute("Aple", "#[derive(Hash)]")).unwrap_err();
    assert_eq!(
        messages(&err),
        ["type_attribute(\"Aple\"): the schema has no type `Aple`"]
    );
    assert_eq!(
        err.diagnostics[0].help.as_deref(),
        Some("did you mean `Apple`?")
    );
    let err = render(Config::new().type_attribute("Int", "#[x]")).unwrap_err();
    assert_eq!(
        messages(&err),
        [
            "type_attribute(\"Int\"): `Int` has no generated type to put an attribute on: it is a scalar"
        ]
    );
    let err = render(
        Config::new()
            .map_type("Apple", "crate::Apple")
            .type_attribute("Apple", "#[x]"),
    )
    .unwrap_err();
    assert_eq!(
        messages(&err),
        [
            "type_attribute(\"Apple\"): `Apple` has no generated type to put an attribute on: it is mapped to `crate::Apple`"
        ]
    );
    // `Query` has only resolver methods: no struct.
    let err = render(Config::new().type_attribute("Query", "#[x]")).unwrap_err();
    assert_eq!(
        messages(&err),
        [
            "type_attribute(\"Query\"): `Query` has no generated type to put an attribute on: every field is a resolver method"
        ]
    );
    // Where it applies, it still does.
    let code = render(Config::new().type_attribute("Apple", "#[non_exhaustive]")).unwrap();
    assert!(
        code.contains("#[non_exhaustive]\n    pub struct Apple {"),
        "{code}"
    );
}

/// `LaterReplacesEarlier`: `extra_field` given twice emitted both (`k` and
/// `k_2`, both written to key `k`); like every other option, the later
/// one now replaces the earlier.
#[test]
fn an_extra_field_given_twice_is_replaced() {
    let code = render(
        Config::new()
            .extra_field("Apple", "k", "String")
            .extra_field("Apple", "k", "u8"),
    )
    .unwrap();
    assert!(code.contains("pub k: u8,\n"), "{code}");
    assert!(!code.contains("k_2"), "{code}");
    assert!(!code.contains("pub k: String"), "{code}");
}

// ---------------------------------------------------------------------------
// Output (spec/Output.tla)
// ---------------------------------------------------------------------------

/// `ReadersSeeWhole`, `WholeAtRest`: the file was rewritten in place
/// (truncate, then write), so a reader (another build's rustc) could see it
/// empty or half written, and a killed or failing write left it so. It is
/// now replaced by renaming a complete temporary file over it: a reader
/// holding the old file still reads the whole old content.
#[cfg(unix)]
#[test]
fn the_output_is_replaced_not_rewritten_in_place() {
    use std::io::Read;

    let dir = scratch("replace");
    let out = dir.join("schema.rs");
    std::fs::write(&out, "// the previous output\n").unwrap();
    let mut reader = std::fs::File::open(&out).unwrap();
    let generated = Generator::new()
        .schema_str("s.graphql", SDL)
        .write_to(&out)
        .generate()
        .unwrap();
    assert!(generated.written);
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "// the previous output\n");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), generated.code);
    // No temporary file is left behind.
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["schema.rs"]);
}

// ---------------------------------------------------------------------------
// The emitter's indentation
// ---------------------------------------------------------------------------

/// The module wrapper re-indented every line of the body, including the
/// lines of the embedded SDL string literal, so the SDL the server read
/// (and served) was not the schema: `  a: Int` became `      a: Int` and
/// a trailing `    ` line was added.
#[test]
fn embedded_sdl_is_the_source_text_inside_a_module() {
    let sdl = "type Query {\n  a: Int\n}\n";
    let code = Generator::new()
        .schema_str("s.graphql", sdl)
        .module("schema")
        .render()
        .unwrap();
    assert!(
        code.contains(&format!("r\"{sdl}\"")),
        "the SDL literal is not the source:\n{code}"
    );
}
