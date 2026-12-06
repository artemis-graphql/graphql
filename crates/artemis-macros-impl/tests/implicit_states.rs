//! The implicit-state findings of `spec/` (see `spec/README.md`), at the
//! token level: `outcomes_agree_with_the_model` pins `spec/Expansion.tla`;
//! every other test reproduces one bug of the as-is models (it fails on
//! the code before the fix).

use proc_macro2::TokenStream;
use quote::quote;

const SCHEMA: &str = "../artemis-macros/tests/fixtures/library.graphql";

fn text(tokens: &TokenStream) -> String {
    tokens.to_string()
}

/// The `compile_error!` messages of an expansion.
fn errors(tokens: &TokenStream) -> Vec<String> {
    let out = text(tokens);
    out.split("compile_error ! {")
        .skip(1)
        .map(|s| {
            let start = s.find('"').expect("a message") + 1;
            let end = s[start..].find("\" }").expect("a message") + start;
            s[start..end].replace("\\\"", "\"")
        })
        .collect()
}

fn assert_error(tokens: &TokenStream, needle: &str) {
    let errs = errors(tokens);
    assert!(
        errs.iter().any(|e| e.contains(needle)),
        "no error containing {needle:?} in {errs:#?}"
    );
}

// ---------------------------------------------------------------------------
// spec/Expansion.tla

/// One problem a row can have (`spec/Expansion.tla`'s inputs).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Problem {
    None,
    ArgsSyntax,
    ArgsKey,
    Target,
    Param,
    Schema,
    Sdl,
    /// A stream-returning function returns nothing (`planErr`).
    Plan,
}

const PROBLEMS: [Problem; 8] = [
    Problem::None,
    Problem::ArgsSyntax,
    Problem::ArgsKey,
    Problem::Target,
    Problem::Param,
    Problem::Schema,
    Problem::Sdl,
    Problem::Plan,
];

/// The message each problem is reported with.
fn marker(p: Problem) -> &'static str {
    match p {
        Problem::None => unreachable!(),
        Problem::ArgsSyntax => "expected `,`",
        Problem::ArgsKey => "unknown argument `nmae`",
        Problem::Target => "takes the field name as a string",
        Problem::Param => "converted into owned values",
        Problem::Schema => "does not exist",
        Problem::Sdl => "has no field `cuont`",
        Problem::Plan => "`impl Stream<Item = T>`",
    }
}

fn schema_arg(p: Problem) -> TokenStream {
    if p == Problem::Schema {
        quote!(schema = "missing.graphql")
    } else {
        quote!(schema = #SCHEMA)
    }
}

/// `#[query(..)]` (on a free function, or a method when `method`) with
/// problem `p` (a field resolver has no plan problem).
fn query_row(p: Problem, method: bool) -> Option<TokenStream> {
    if p == Problem::Plan {
        return None;
    }
    let marker_args = match p {
        Problem::ArgsSyntax => quote!(name "count"),
        Problem::ArgsKey => quote!(nmae = "x"),
        Problem::Target => quote!(Count),
        _ => quote!(),
    };
    let name = if p == Problem::Sdl {
        quote!(cuont)
    } else {
        quote!(count)
    };
    let extra = if p == Problem::Param {
        quote!(, s: &str)
    } else {
        quote!()
    };
    let schema = schema_arg(p);
    Some(if method {
        artemis_macros_impl::resolvers(
            schema,
            quote! {
                impl R {
                    #[query(#marker_args)]
                    fn #name(#[data] db: &Db #extra) -> i32 { 1 }
                }
            },
        )
    } else {
        let args = if marker_args.is_empty() {
            schema
        } else {
            quote!(#schema, #marker_args)
        };
        artemis_macros_impl::query(
            args,
            quote! { fn #name(#[data] db: &Db #extra) -> i32 { 1 } },
        )
    })
}

/// `#[query(stream)]` (an async-list resolver; on a free function, or a
/// method when `method`) with problem `p`: `stream` goes through the same
/// `function` / `resolvers` paths, with the plan refusing a unit return.
fn stream_row(p: Problem, method: bool) -> TokenStream {
    let marker_args = match p {
        Problem::ArgsSyntax => quote!(name "titles", stream),
        Problem::ArgsKey => quote!(stream, nmae = "x"),
        Problem::Target => quote!(Titles, stream),
        _ => quote!(stream),
    };
    let name = if p == Problem::Sdl {
        quote!(cuont)
    } else {
        quote!(titles)
    };
    let extra = if p == Problem::Param {
        quote!(, s: &str)
    } else {
        quote!()
    };
    let ret = if p == Problem::Plan {
        quote!()
    } else {
        quote!(-> impl Stream<Item = String> + Send + use<>)
    };
    let item = quote! { fn #name(#[data] db: &Db #extra) #ret { iter([]) } };
    let schema = schema_arg(p);
    if method {
        artemis_macros_impl::resolvers(
            schema,
            quote! {
                impl R {
                    #[query(#marker_args)]
                    #item
                }
            },
        )
    } else {
        artemis_macros_impl::query(quote!(#schema, #marker_args), item)
    }
}

/// `#[subscription(..)]` (on a free function, or a method when `method`)
/// with problem `p`: the marker PR #36 added goes through the same
/// `function` / `resolvers` paths, so it has the same outcomes.
fn subscription_row(p: Problem, method: bool) -> TokenStream {
    const SUBSCRIPTIONS: &str = "../artemis-macros/tests/fixtures/subscriptions.graphql";
    let marker_args = match p {
        Problem::ArgsSyntax => quote!(name "ticks"),
        Problem::ArgsKey => quote!(nmae = "x"),
        Problem::Target => quote!(Ticks),
        _ => quote!(),
    };
    let name = if p == Problem::Sdl {
        quote!(cuont)
    } else {
        quote!(ticks)
    };
    let extra = if p == Problem::Param {
        quote!(, s: &str)
    } else {
        quote!()
    };
    let schema = if p == Problem::Schema {
        quote!(schema = "missing.graphql")
    } else {
        quote!(schema = #SUBSCRIPTIONS)
    };
    let ret = if p == Problem::Plan {
        quote!()
    } else {
        quote!(-> impl Stream<Item = i32> + Send + 'static)
    };
    let item = quote! {
        fn #name(#[data] db: &Db #extra) #ret { iter(0..1) }
    };
    if method {
        artemis_macros_impl::resolvers(
            schema,
            quote! {
                impl R {
                    #[subscription(#marker_args)]
                    #item
                }
            },
        )
    } else {
        let args = if marker_args.is_empty() {
            schema
        } else {
            quote!(#schema, #marker_args)
        };
        artemis_macros_impl::subscription(args, item)
    }
}

/// `#[derive(InputObject)]` with problem `p` (a derive has no target).
fn derive_row(p: Problem) -> Option<TokenStream> {
    if p == Problem::Plan {
        return None;
    }
    let schema = schema_arg(p);
    let container = match p {
        Problem::ArgsSyntax => quote!(#[graphql(#schema name "BookFilter")]),
        Problem::ArgsKey => quote!(#[graphql(#schema, nmae = "x")]),
        Problem::Target => return None,
        _ => quote!(#[graphql(#schema)]),
    };
    let field = match p {
        Problem::Param => quote!(#[graphql(name = 3)] title_contains: Option<String>),
        Problem::Sdl => quote!(cuont: Option<String>),
        _ => quote!(title_contains: Option<String>),
    };
    Some(artemis_macros_impl::derive_input_object(quote! {
        #container
        struct BookFilter { #field, limit: i32 }
    }))
}

/// `FnOutcome` / `MethodOutcome` / `DeriveOutcome` of the spec for rows with
/// at most one problem: exactly that problem is reported, the item compiles
/// without helper attributes, and the registration / impl is emitted.
#[test]
fn outcomes_agree_with_the_model() {
    for p in PROBLEMS {
        let rows = [
            ("fn", query_row(p, false), "fn register_"),
            ("method", query_row(p, true), "Registration for R"),
            ("fn", Some(stream_row(p, false)), "fn register_"),
            ("method", Some(stream_row(p, true)), "Registration for R"),
            ("fn", Some(subscription_row(p, false)), "fn register_"),
            (
                "method",
                Some(subscription_row(p, true)),
                "Registration for R",
            ),
            ("derive", derive_row(p), "FromValue for BookFilter"),
        ];
        for (kind, out, emitted) in rows {
            let Some(out) = out else { continue };
            let errs = errors(&out);
            let reported: Vec<Problem> = PROBLEMS[1..]
                .iter()
                .copied()
                .filter(|q| errs.iter().any(|e| e.contains(marker(*q))))
                .collect();
            let p_derive = if kind == "derive" && p == Problem::Param {
                // A field's `#[graphql]` problem.
                errs.iter()
                    .any(|e| e.contains("expected a string literal after `name =`"))
            } else {
                false
            };
            match p {
                Problem::None => assert!(errs.is_empty(), "{kind} {p:?}: {errs:#?}"),
                _ if p_derive => assert_eq!(errs.len(), 1, "{kind} {p:?}: {errs:#?}"),
                _ => {
                    assert_eq!(reported, [p], "{kind} {p:?}: {errs:#?}");
                    assert_eq!(errs.len(), 1, "{kind} {p:?}: {errs:#?}");
                }
            }
            let out = text(&out);
            assert!(
                out.replace(' ', "").contains(&emitted.replace(' ', "")),
                "{kind} {p:?}: {out}"
            );
            assert!(!out.contains("# [data]"), "{kind} {p:?}: {out}");
        }
    }
}

// ---------------------------------------------------------------------------
// spec/asis/AttrArgsAsIs.tla

/// `BatchIsNeverAType`: `#[entity(batch)]` in `#[resolvers(Product)]`
/// registered an entity resolver for a type named `batch`.
#[test]
fn batch_is_a_keyword_not_an_entity_type() {
    let out = artemis_macros_impl::resolvers(
        quote!(Product),
        quote! {
            impl R {
                #[entity(batch)]
                async fn products(skus: Vec<String>) -> Vec<Value> { Vec::new() }
            }
        },
    );
    let code = text(&out);
    assert!(errors(&out).is_empty(), "{:#?}", errors(&out));
    assert!(code.contains(". entity_batch (\"Product\""), "{code}");
    assert!(!code.contains("\"batch\""), "{code}");
    // Without a default type it is an error, not a type.
    let out = artemis_macros_impl::entity(
        quote!(batch),
        quote! { async fn products(skus: Vec<String>) -> Vec<Value> { Vec::new() } },
    );
    assert_error(&out, "`batch` is a keyword, not a type");
}

/// `LoaderNameHonoured`: `loader_name` next to `batch` was dropped.
#[test]
fn loader_name_without_a_loader_is_rejected_next_to_batch() {
    let out = artemis_macros_impl::entity(
        quote!(Product, batch, loader_name = "products"),
        quote! { async fn products(skus: Vec<String>) -> Vec<Value> { Vec::new() } },
    );
    assert_error(&out, "`loader_name` needs `loader = L`");
}

/// `NoDuplicateEntityKey` / `NoDuplicateName`: a key given twice silently
/// took the last value.
#[test]
fn a_key_given_twice_is_rejected() {
    let out = artemis_macros_impl::query(
        quote!(name = "x", name = "y"),
        quote! { fn f() -> i32 { 1 } },
    );
    assert_error(&out, "`name` is given twice");
    let out = artemis_macros_impl::entity(
        quote!(Product, loader = A, loader = B),
        quote! { fn f(sku: String) -> String { sku } },
    );
    assert_error(&out, "`loader` is given twice");
    let out = artemis_macros_impl::derive_enum(quote! {
        #[graphql(name = "A")]
        #[graphql(name = "B")]
        enum E { X }
    });
    assert_error(&out, "`name` is given twice");
}

/// `NameNotDropped`: `#[query("a", name = "b")]` and
/// `#[arg("x", name = "y")]` silently used the positional name.
#[test]
fn a_name_given_twice_is_rejected() {
    let out = artemis_macros_impl::query(quote!("a", name = "b"), quote! { fn f() -> i32 { 1 } });
    assert_error(&out, "the field is named twice");
    let out = artemis_macros_impl::query(
        quote!(),
        quote! { fn f(#[arg("x", name = "y")] v: i32) -> i32 { v } },
    );
    assert_error(&out, "#[arg] is named twice");
}

/// `NoDuplicateFieldOption` / `FieldNameHonoured`: `default` given twice
/// (or as a flag and an expression), and `name` on a `skip` field, were
/// silently resolved.
#[test]
fn conflicting_input_field_options_are_rejected() {
    let out = artemis_macros_impl::derive_input_object(quote! {
        struct F { #[graphql(default, default = 3)] a: i32 }
    });
    assert_error(&out, "`default` is given twice");
    let out = artemis_macros_impl::derive_input_object(quote! {
        struct F { #[graphql(default, default)] a: i32 }
    });
    assert_error(&out, "`default` is given twice");
    let out = artemis_macros_impl::derive_input_object(quote! {
        struct F { #[graphql(skip, name = "b")] a: i32 }
    });
    assert_error(&out, "remove `name`");
}

/// `NoCollidingVariants`: two variants with one GraphQL name; the second
/// could never be parsed (rustc's unreachable-pattern lint is silent in
/// macro output).
#[test]
fn enum_variants_with_one_graphql_name_are_rejected() {
    let out = artemis_macros_impl::derive_enum(quote! {
        enum Color { Red, #[graphql(name = "RED")] Crimson }
    });
    assert_error(&out, "`RED` is already the GraphQL name of variant `Red`");
}

// ---------------------------------------------------------------------------
// spec/asis/ParamsAsIs.tla

/// `EveryParamSupplied`: a dataloader-backed entity's key closure only
/// passes key fields, so an `EntityCtx` / `DataLoader` / `Representation`
/// parameter made the call short by one (an unspanned arity error).
#[test]
fn a_loader_entity_takes_only_key_fields() {
    for param in [
        quote!(ctx: EntityCtx<'_>),
        quote!(loader: DataLoader<String, L>),
        quote!(rep: Representation),
    ] {
        let out = artemis_macros_impl::entity(
            quote!(Product, loader = L),
            quote! { fn key(#param, sku: String) -> String { sku } },
        );
        assert_error(&out, "only takes key fields");
    }
}

/// `MovedAtMostOnce`: a by-value `Ctx` / `Representation` next to another
/// use of it made the generated call move a value twice (a borrow error on
/// the macro).
#[test]
fn a_moved_context_or_representation_is_taken_once() {
    let out = artemis_macros_impl::query(
        quote!(),
        quote! { fn f(a: &Ctx<'_>, b: Ctx<'_>) -> i32 { 1 } },
    );
    assert_error(&out, "the context is taken by another parameter");
    let out = artemis_macros_impl::entity(
        quote!(Product),
        quote! { fn f(a: Representation, b: &Representation) -> Value { Value::Null } },
    );
    assert_error(&out, "the representation is taken by another parameter");
    // Borrowing twice is fine.
    let out = artemis_macros_impl::query(
        quote!(),
        quote! { fn f(a: &Ctx<'_>, b: &Ctx<'_>) -> i32 { 1 } },
    );
    assert!(errors(&out).is_empty(), "{:#?}", errors(&out));
}

// ---------------------------------------------------------------------------
// spec/asis/ExpansionAsIs.tla

/// `HelpersStripped` / `ParamErrorsReported`: a method whose attribute
/// arguments were wrong kept its `#[data]` / `#[arg]` attributes (rustc:
/// "cannot find attribute") and its parameter errors went unreported.
#[test]
fn a_method_with_wrong_arguments_is_still_stripped_and_checked() {
    let out = artemis_macros_impl::resolvers(
        quote!(),
        quote! {
            impl R {
                #[query(nmae = "x")]
                fn a(#[data] db: &Db, #[arg("y")] y: i32, bad: &str) -> i32 { 1 }
            }
        },
    );
    let code = text(&out);
    assert!(
        !code.contains("# [data]") && !code.contains("# [arg"),
        "{code}"
    );
    assert_error(&out, "unknown argument `nmae`");
    assert_error(&out, "converted into owned values");
}

/// `ImplEmitted`: a derive with an error emitted no impl, so every use of
/// the type was a second error (`the trait FromValue is not implemented`).
#[test]
fn a_derive_with_errors_still_implements_its_traits() {
    let out = artemis_macros_impl::derive_input_object(quote! {
        struct Filter { #[graphql(nmae = "x")] a: i32 }
    });
    let code = text(&out);
    assert!(code.contains("FromValue for Filter"), "{code}");
    assert_error(&out, "unknown argument `nmae`");
    let out = artemis_macros_impl::derive_enum(quote! { struct NotAnEnum; });
    let code = text(&out);
    assert!(code.contains("FromValue for NotAnEnum"), "{code}");
    assert!(code.contains("IntoValue for NotAnEnum"), "{code}");
    let out = artemis_macros_impl::derive_scalar(quote! {
        #[graphql(serialize = s)]
        struct Sku(String);
    });
    let code = text(&out);
    assert!(code.contains("fn register_scalar"), "{code}");
    assert_error(&out, "`serialize` needs `parse` too");
}

/// `NoSpuriousTargetError`: unparsable arguments were replaced by empty
/// ones, from which a second, invented error was derived ("name the
/// field's type").
#[test]
fn unparsable_arguments_are_reported_once() {
    let out = artemis_macros_impl::resolver(
        quote!(Product warehouse),
        quote! { fn warehouse() -> i32 { 1 } },
    );
    let errs = errors(&out);
    assert_eq!(errs.len(), 1, "{errs:#?}");
    let out = artemis_macros_impl::resolvers(
        quote!(Product warehouse),
        quote! {
            impl R {
                #[resolver]
                fn warehouse() -> i32 { 1 }
            }
        },
    );
    let errs = errors(&out);
    assert_eq!(errs.len(), 1, "{errs:#?}");
}

/// `#[subscription]` with another registration marker on one method is
/// refused like any two markers (one registration per method), in either
/// order.
#[test]
fn subscription_and_another_marker_on_one_method() {
    for (first, second) in [
        (quote!(subscription), quote!(query)),
        (quote!(query), quote!(subscription)),
        (quote!(subscription), quote!(resolver(Subscription.ticks))),
    ] {
        let out = artemis_macros_impl::resolvers(
            quote!(schema = "../artemis-macros/tests/fixtures/subscriptions.graphql"),
            quote! {
                impl R {
                    #[#first]
                    #[#second]
                    fn ticks() -> impl Stream<Item = i32> + Send + 'static { iter(0..1) }
                }
            },
        );
        assert_error(&out, "a method takes one registration attribute");
        // The first marker is used: a `#[query]` is told the stream is
        // `#[subscription]`'s (not to "write an async fn").
        let errs = errors(&out);
        assert!(!errs.iter().any(|e| e.contains("impl Future")), "{errs:#?}");
    }
    let out = artemis_macros_impl::query(
        quote!(schema = "../artemis-macros/tests/fixtures/subscriptions.graphql"),
        quote! { fn hello() -> impl Stream<Item = i32> + Send + 'static { iter(0..1) } },
    );
    assert_error(
        &out,
        "`Query.hello` is not a list and not a subscription field",
    );
}

/// `StreamHint` in `spec/Expansion.tla`, row by row: a field resolver
/// (no `stream`) returning `impl Stream` is told what its field can do,
/// with one error per problem.
#[test]
fn stream_hints_agree_with_the_model() {
    const SUBSCRIPTIONS: &str = "../artemis-macros/tests/fixtures/subscriptions.graphql";
    let item = |name: TokenStream| {
        quote! { fn #name() -> impl Stream<Item = String> + Send + 'static { iter([]) } }
    };
    // (streamed, expansion, the one expected message)
    let rows = [
        (
            "unknown",
            artemis_macros_impl::query(quote!(), item(quote!(titles))),
            "a resolver returns one value, not a stream: a list field may return a stream of \
             its items with `stream` (#[query(\"titles\", stream)]); a stream of events is \
             returned by a `#[subscription]` function, on a subscription root field",
        ),
        (
            "unknown",
            artemis_macros_impl::resolver(quote!(Book.titles), item(quote!(titles))),
            "(#[resolver(Book.titles, stream)])",
        ),
        (
            "list",
            artemis_macros_impl::query(quote!(schema = #SCHEMA), item(quote!(titles))),
            "`Query.titles` is a list field, which may stream its items: add `stream` \
             (#[query(\"titles\", stream)]) to register this function as its async-list \
             resolver",
        ),
        (
            "subscriptionRoot",
            artemis_macros_impl::resolver(
                quote!(schema = #SUBSCRIPTIONS, Subscription.ticks),
                item(quote!(ticks)),
            ),
            "`Subscription` is the subscription root",
        ),
        (
            "single",
            artemis_macros_impl::query(quote!(schema = #SCHEMA), item(quote!(count))),
            "`Query.count` is not a list and not a subscription field, so its resolver returns \
             one value, not a stream",
        ),
    ];
    for (streamed, out, want) in rows {
        let errs = errors(&out);
        assert_eq!(errs.len(), 1, "{streamed}: {errs:#?}");
        assert!(errs[0].contains(want), "{streamed}: {errs:#?}");
        // HintAddStreamOnlyForLists / HintOneValueOnlyForSingles /
        // HintSpecificWhenKnown.
        let add = errs[0].contains("add `stream`");
        let one = errs[0].contains("is not a list and not a subscription field");
        let either = errs[0].contains("a resolver returns one value, not a stream");
        assert!(!add || streamed == "list", "{streamed}: {errs:#?}");
        assert!(!either || streamed == "unknown", "{streamed}: {errs:#?}");
        assert!(!one || streamed != "unknown", "{streamed}: {errs:#?}");
    }
    // An unknown field with a schema: the SDL error, and the hint naming
    // both ways (the field is unknown).
    let out = artemis_macros_impl::query(quote!(schema = #SCHEMA), item(quote!(cuont)));
    assert_error(&out, "has no field `cuont`");
    assert_error(&out, "a resolver returns one value, not a stream");
    assert_eq!(errors(&out).len(), 2);
}
