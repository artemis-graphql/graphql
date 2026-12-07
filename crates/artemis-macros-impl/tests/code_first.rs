//! Direct `proc_macro2` expansion tests for `artemis_macros_impl::code_first`.

use artemis_macros_impl::code_first;
use quote::quote;

#[test]
fn simple_object_expands_into_value_from_value_and_graphql_type() {
    let out = code_first::derive_simple_object(quote! {
        /// A book.
        #[graphql(key = "id", complex)]
        struct Book {
            id: Id,
            title: String,
            #[graphql(internal)]
            author_id: i64,
        }
    })
    .to_string();

    assert!(out.contains("IntoValue"), "{out}");
    assert!(out.contains("FromValue"), "{out}");
    assert!(out.contains("GraphQLType"), "{out}");
    assert!(out.contains("OutputType"), "{out}");
    assert!(out.contains("ComplexObject"), "{out}");
    assert!(out.contains("DirectiveMeta :: key"), "{out}");
    assert!(out.contains("\"authorId\""), "{out}");
}

#[test]
fn simple_object_with_skip_omits_from_value() {
    let out = code_first::derive_simple_object(quote! {
        struct Holder {
            id: Id,
            #[graphql(skip)]
            secret: String,
        }
    })
    .to_string();

    assert!(out.contains("IntoValue"), "{out}");
    assert!(!out.contains("FromValue"), "{out}");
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
    assert!(ext.contains("register_object_extension"), "{ext}");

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
    let err = code_first::derive_simple_object(quote! {
        struct Tuple(i64);
    })
    .to_string();
    assert!(err.contains("compile_error"), "{err}");

    let err = code_first::derive_enum(quote! {
        enum Bad { WithData(i64) }
    })
    .to_string();
    assert!(err.contains("compile_error"), "{err}");

    let err = code_first::derive_scalar(quote! {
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
}
