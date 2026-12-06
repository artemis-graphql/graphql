//! Every row of `spec/Options.tla`: each `Config` option on each kind of
//! type, rendered with and without the option. The outcome is "error"
//! (generation fails), "effect" (the output changes), "ignored" (accepted,
//! output unchanged) or "both" (an option given twice emitted twice); the
//! model allows only "error" and "effect".

use artemis_codegenerator::{Config, Generator, ScalarType};

const SDL: &str = "scalar Json\n\
    enum E { A }\n\
    input I { a: Int }\n\
    interface N { id: ID }\n\
    union U = O\n\
    type O implements N { id: ID ls: [Int] }\n\
    type M { m: Int ls: [Int] }\n\
    type Query { o: O m: M n: N u: U e(i: I): E j: Json ls: [Int] }\n\
    type Subscription { s: Int ls: [Int] }\n";

const OPTIONS: [&str; 8] = [
    "scalar",
    "map_type",
    "rename_type",
    "resolve",
    "extra_field",
    "type_attribute",
    "subscription_event",
    "list_stream",
];

/// (target in the model, GraphQL type, a field of it)
const TARGETS: [(&str, &str, &str); 12] = [
    ("missing", "Nope", "x"),
    ("builtin", "Int", "x"),
    ("scalar", "Json", "x"),
    ("enum", "E", "A"),
    ("input", "I", "a"),
    ("interface", "N", "id"),
    ("union", "U", "x"),
    ("object", "O", "id"),
    ("mapped", "M", "m"),
    ("rootBare", "Query", "o"),
    ("rootStruct", "Query", "o"),
    ("subscription", "Subscription", "s"),
];

/// The configuration every row starts from: `Json` and `M` mapped.
fn base() -> Config {
    Config::new()
        .scalar("Json", ScalarType::new("artemis_server::Value"))
        .map_type("M", "crate::M")
}

/// The schema of a row: for "rootStruct", another type refers to `Query`,
/// which gives it a struct.
fn sdl(target: &str) -> String {
    if target == "rootStruct" {
        format!("{SDL}type Back {{ q: Query }}\nextend type Query {{ back: Back }}\n")
    } else {
        SDL.to_owned()
    }
}

fn apply(config: Config, option: &str, name: &str, field: &str, twice: bool) -> Config {
    match option {
        "scalar" => config.scalar(name, ScalarType::new("u64")),
        "map_type" => config.map_type(name, "crate::Other"),
        "rename_type" => config.rename_type(name, "Renamed"),
        // async, so that it changes a root field too
        "resolve" => config.resolve_async(format!("{name}.{field}")),
        "extra_field" if twice => config
            .extra_field(name, "k", "String")
            .extra_field(name, "k", "u8"),
        "extra_field" => config.extra_field(name, "k", "u8"),
        "type_attribute" => config.type_attribute(name, "#[allow(dead_code)]"),
        "subscription_event" => config.subscription_event(format!("{name}.{field}"), "u8"),
        // on the type's list field `ls`
        "list_stream" => config.list_stream(format!("{name}.ls")),
        _ => unreachable!(),
    }
}

fn render(sdl: &str, config: Config) -> Result<String, String> {
    Generator::new()
        .schema_str("s.graphql", sdl)
        .config(config)
        .render()
        .map_err(|e| e.to_string())
}

/// spec/Options.tla `Outcome`.
fn model(option: &str, target: &str) -> &'static str {
    let objects = ["object", "mapped", "rootBare", "rootStruct", "subscription"];
    let ok = match (option, target) {
        (_, "missing") => false,
        ("scalar", t) => matches!(t, "builtin" | "scalar"),
        ("map_type", t) => !matches!(t, "builtin" | "scalar"),
        ("rename_type", t) => t != "builtin",
        ("resolve", t) => objects.contains(&t),
        ("extra_field", t) => objects.contains(&t) && t != "mapped",
        ("type_attribute", t) => matches!(
            t,
            "enum" | "input" | "interface" | "union" | "object" | "rootStruct"
        ),
        ("subscription_event", t) => t == "subscription",
        ("list_stream", t) => objects.contains(&t) && t != "subscription",
        _ => unreachable!(),
    };
    if ok { "effect" } else { "error" }
}

#[test]
fn outcomes_agree_with_the_model() {
    let mut rows = 0;
    let mut wrong = Vec::new();
    for option in OPTIONS {
        for (target, name, field) in TARGETS {
            for twice in [false, true] {
                if twice && option != "extra_field" {
                    continue;
                }
                rows += 1;
                let sdl = sdl(target);
                let without = render(&sdl, base()).expect("the base configuration is valid");
                let outcome = match render(&sdl, apply(base(), option, name, field, twice)) {
                    Err(_) => "error",
                    Ok(code) if code == without => "ignored",
                    Ok(code) if code.contains("k_2") => "both",
                    Ok(_) => "effect",
                };
                let expected = model(option, target);
                if outcome != expected {
                    wrong.push(format!(
                        "{option} on {target} (twice: {twice}): {outcome}, model: {expected}"
                    ));
                }
            }
        }
    }
    assert_eq!(rows, 108);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
