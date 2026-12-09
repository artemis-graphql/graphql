//! Direct `proc_macro2` expansion tests for `artemis_macros_impl::code_first`.

use artemis_macros_impl::code_first;
use quote::quote;

#[test]
fn simple_object_expands_typed_object_into_value_and_graphql_type() {
    let out = artemis_macros_impl::derive_simple_object(quote! {
        /// A book.
        #[graphql(key = "id", complex)]
        struct Book {
            id: Id,
            title: String,
            #[graphql(skip)]
            author_id: i64,
        }
    })
    .to_string();

    assert!(out.contains("TypedObject"), "{out}");
    assert!(out.contains("IntoValue"), "{out}");
    assert!(out.contains("AsFieldValue"), "{out}");
    assert!(out.contains("GraphQLType"), "{out}");
    assert!(out.contains("OutputType"), "{out}");
    assert!(out.contains("ComplexObject"), "{out}");
    assert!(out.contains("DirectiveMeta :: key"), "{out}");
    // Skipped fields stay on the Rust struct (reachable via `&self` / `ctx.parent`)
    // and are never exposed as GraphQL fields.
    assert!(!out.contains("\"authorId\""), "{out}");
}

#[test]
fn simple_object_with_skip_still_implements_typed_object() {
    let out = artemis_macros_impl::derive_simple_object(quote! {
        struct Holder {
            id: Id,
            #[graphql(skip)]
            secret: String,
        }
    })
    .to_string();

    assert!(out.contains("TypedObject"), "{out}");
    assert!(out.contains("IntoValue"), "{out}");
    assert!(!out.contains("\"secret\""), "{out}");
}

#[test]
fn object_modes_expand_expected_traits() {
    let obj = code_first::object(
        quote!(),
        quote! {
            impl Query {
                fn hello(&self, #[graphql(default = "world")] name: String) -> String {
                    name
                }
            }
        },
    )
    .to_string();
    assert!(obj.contains("ObjectType"), "{obj}");
    assert!(obj.contains("default_value"), "{obj}");

    let ext = code_first::object(
        quote!(extends, name = "Query"),
        quote! {
            impl QueryExt {
                fn extra() -> i64 { 1 }
            }
        },
    )
    .to_string();
    assert!(ext.contains("ObjectExtension"), "{ext}");
    assert!(ext.contains("augment_object"), "{ext}");

    let sub = code_first::object(
        quote!(subscription),
        quote! {
            impl Subscription {
                fn ticks() -> impl Stream<Item = i64> + Send + 'static {
                    todo!()
                }
            }
        },
    )
    .to_string();
    assert!(sub.contains("SubscriptionType"), "{sub}");
    assert!(sub.contains("subscription"), "{sub}");
}

#[test]
fn invalid_inputs_produce_compile_errors() {
    let err = artemis_macros_impl::derive_simple_object(quote! {
        struct Tuple(i64);
    })
    .to_string();
    assert!(err.contains("compile_error"), "{err}");

    let err = artemis_macros_impl::derive_enum(quote! {
        enum Bad { WithData(i64) }
    })
    .to_string();
    assert!(err.contains("compile_error"), "{err}");

    let err = artemis_macros_impl::derive_scalar(quote! {
        #[graphql(serialize = ser)]
        struct BadScalar(i64);
    })
    .to_string();
    assert!(err.contains("compile_error"), "{err}");

    let err = code_first::object(
        quote!(complex, extends),
        quote! {
            impl Foo {
                fn bar() -> i64 { 1 }
            }
        },
    )
    .to_string();
    assert!(err.contains("compile_error"), "{err}");

    let err = code_first::object(
        quote!(complex),
        quote! {
            impl Product {
                #[entity(loader = ProductLoader)]
                fn product_reference(sku: String) -> String { sku }
            }
        },
    )
    .to_string();
    assert!(err.contains("compile_error"), "{err}");
    assert!(err.contains("entity_key"), "{err}");
}

#[test]
fn object_entity_forms_expand_cleanly() {
    let direct = code_first::object(
        quote!(complex),
        quote! {
            #[entity(key = "sku", loader = ProductLoader)]
            impl Product {}
        },
    )
    .to_string();
    assert!(!direct.contains("compile_error"), "{direct}");
    assert!(direct.contains("entity_loader"), "{direct}");
    assert!(!direct.contains("entity_loader_with_key"), "{direct}");
    assert!(!direct.contains("input_field"), "{direct}");

    let from_rep = code_first::object(
        quote!(complex),
        quote! {
            #[entity(from_representation)]
            impl Stub {}
        },
    )
    .to_string();
    assert!(!from_rep.contains("compile_error"), "{from_rep}");
    assert!(
        from_rep.contains("entity_from_representation"),
        "{from_rep}"
    );

    let key_fn = code_first::object(
        quote!(complex),
        quote! {
            impl Product {
                #[entity_key(loader = ProductLoader)]
                fn product_key(sku: String) -> Option<String> {
                    (!sku.is_empty()).then_some(sku)
                }
            }
        },
    )
    .to_string();
    assert!(!key_fn.contains("compile_error"), "{key_fn}");
    assert!(key_fn.contains("entity_loader_with_key"), "{key_fn}");
}
