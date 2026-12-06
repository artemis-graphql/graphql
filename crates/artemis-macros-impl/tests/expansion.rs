//! Expansion output, pinned at the token level (independent of the
//! toolchain): what the macros generate is plain calls into
//! `artemis-server`'s public API, the same calls the hand-written
//! `examples/subgraph` makes.

use quote::quote;

/// Token text without whitespace and trailing commas (`quote!` and
/// rustfmt disagree on both).
fn norm(tokens: &proc_macro2::TokenStream) -> String {
    let s: String = tokens
        .to_string()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    s.replace(",)", ")").replace(",}", "}")
}

/// What every expansion without `schema = ...` adds: this crate's Cargo.toml
/// is tracked, since its `[package.metadata.artemis]` decides whether (and
/// against what) the item is checked, and Cargo does not rebuild a crate
/// when only its metadata changes.
fn manifest_tracking() -> proc_macro2::TokenStream {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    quote!(
        const _: &str = ::core::include_str!(#manifest);
    )
}

#[test]
#[allow(clippy::too_many_lines)]
fn resolvers_expand_to_builder_calls() {
    let tracking = manifest_tracking();
    let out = artemis_macros_impl::resolvers(
        quote!(),
        quote! {
            impl Inventory {
                #[query]
                async fn product(sku: String, products: DataLoader<String, ProductLoader>) -> Result<Option<Value>, Error> {
                    Ok(products.load(sku).await?)
                }
                #[query]
                fn products(first: Option<usize>, #[data] inventory: &Inventory) -> Vec<Value> {
                    todo!()
                }
                #[resolver(Product)]
                async fn warehouse(#[parent("warehouseCode")] code: String, warehouses: DataLoader<String, WarehouseLoader>) -> Result<Value, Error> {
                    todo!()
                }
                #[entity(Product, loader = ProductLoader)]
                fn product_reference(sku: String) -> String { sku }
            }
        },
    );
    let expected = quote! {
        impl Inventory {
            #[allow(clippy::needless_pass_by_value)]
            async fn product(sku: String, products: DataLoader<String, ProductLoader>) -> Result<Option<Value>, Error> {
                Ok(products.load(sku).await?)
            }
            #[allow(clippy::needless_pass_by_value)]
            fn products(first: Option<usize>, inventory: &Inventory) -> Vec<Value> {
                todo!()
            }
            #[allow(clippy::needless_pass_by_value)]
            async fn warehouse(code: String, warehouses: DataLoader<String, WarehouseLoader>) -> Result<Value, Error> {
                todo!()
            }
            #[allow(clippy::needless_pass_by_value)]
            fn product_reference(sku: String) -> String { sku }
        }
        #[automatically_derived]
        impl ::artemis_server::Registration for Inventory {
            fn register(
                self,
                __artemis_builder: ::artemis_server::ServerBuilder,
            ) -> ::artemis_server::ServerBuilder {
                let _ = self;
                let __artemis_builder = __artemis_builder.query_async(
                    "product",
                    move |__artemis_ctx: ::artemis_server::Ctx<'_>| {
                        let __artemis_0 = __artemis_ctx.arg::<String>("sku");
                        let __artemis_1 = __artemis_ctx.loader::<String, ProductLoader>();
                        async move {
                            let __artemis_0 = __artemis_0?;
                            let __artemis_1 = __artemis_1?;
                            Self::product(__artemis_0, __artemis_1)
                                .await
                                .map_err(::artemis_server::Error::from)
                        }
                    },
                );
                let __artemis_builder = __artemis_builder.query(
                    "products",
                    move |__artemis_ctx: ::artemis_server::Ctx<'_>| {
                        let __artemis_0 = __artemis_ctx.arg::<Option<usize>>("first")?;
                        let __artemis_1 = __artemis_ctx.try_data::<Inventory>()?;
                        ::core::result::Result::Ok(Self::products(__artemis_0, __artemis_1))
                    },
                );
                let __artemis_builder = __artemis_builder.resolver_async(
                    "Product",
                    "warehouse",
                    move |__artemis_ctx: ::artemis_server::Ctx<'_>| {
                        let __artemis_0 = __artemis_ctx.parent_as::<String>("warehouseCode");
                        let __artemis_1 = __artemis_ctx.loader::<String, WarehouseLoader>();
                        async move {
                            let __artemis_0 = __artemis_0?;
                            let __artemis_1 = __artemis_1?;
                            Self::warehouse(__artemis_0, __artemis_1)
                                .await
                                .map_err(::artemis_server::Error::from)
                        }
                    },
                );
                let __artemis_builder = __artemis_builder.entity_loader::<String, ProductLoader>(
                    "Product",
                    move |__artemis_rep: &::artemis_server::Representation| {
                        let __artemis_0 = ::artemis_server::input_field::<String>(
                            __artemis_rep.fields(),
                            "Product",
                            "sku",
                        )
                        .ok()?;
                        ::core::option::Option::Some(Self::product_reference(__artemis_0))
                    },
                );
                __artemis_builder
            }
        }
        #tracking
    };
    assert_eq!(norm(&out), norm(&expected));
}

#[test]
fn free_functions_get_a_register_companion() {
    let tracking = manifest_tracking();
    let out = artemis_macros_impl::mutation(
        quote!(name = "addOne"),
        quote! { pub fn add_one(n: i32, #[data] step: Option<&Step>) -> i32 { n + 1 } },
    );
    let expected = quote! {
        #[allow(clippy::needless_pass_by_value)]
        pub fn add_one(n: i32, step: Option<&Step>) -> i32 { n + 1 }
        #[doc = "Registers [`add_one`] on a `ServerBuilder` (generated by `#[mutation]`): pass it to `ServerBuilder::register`."]
        pub fn register_add_one(__artemis_builder: ::artemis_server::ServerBuilder) -> ::artemis_server::ServerBuilder {
            let __artemis_builder = __artemis_builder.mutation("addOne", move |__artemis_ctx: ::artemis_server::Ctx<'_>| {
                let __artemis_0 = __artemis_ctx.arg::<i32>("n")?;
                let __artemis_1 = __artemis_ctx.data::<Step>();
                ::core::result::Result::Ok(add_one(__artemis_0, __artemis_1))
            });
            __artemis_builder
        }
        #tracking
    };
    assert_eq!(norm(&out), norm(&expected));
}

#[test]
fn derives_use_the_public_helpers() {
    let tracking = manifest_tracking();
    let out = artemis_macros_impl::derive_enum(
        quote! { enum Status { InStock, #[graphql(name = "GONE")] SoldOut } },
    );
    let expected = quote! {
        #[automatically_derived]
        impl ::artemis_server::FromValue for Status {
            fn from_value(__artemis_value: &::artemis_server::Value) -> ::core::result::Result<Self, ::artemis_server::Error> {
                match ::artemis_server::enum_value(__artemis_value, "Status")? {
                    "IN_STOCK" => ::core::result::Result::Ok(Self::InStock),
                    "GONE" => ::core::result::Result::Ok(Self::SoldOut),
                    __artemis_other => ::core::result::Result::Err(::artemis_server::unknown_enum_value("Status", __artemis_other)),
                }
            }
        }
        #[automatically_derived]
        impl ::artemis_server::IntoValue for Status {
            fn into_value(self) -> ::artemis_server::Value {
                ::artemis_server::Value::Enum(::std::string::String::from(match self {
                    Self::InStock => "IN_STOCK",
                    Self::SoldOut => "GONE",
                }))
            }
        }
        #tracking
    };
    assert_eq!(norm(&out), norm(&expected));

    let out = artemis_macros_impl::derive_input_object(quote! {
        struct Filter { title_contains: Option<String>, #[graphql(default = 10)] limit: usize }
    });
    let expected = quote! {
        #[automatically_derived]
        impl ::artemis_server::FromValue for Filter {
            fn from_value(__artemis_value: &::artemis_server::Value) -> ::core::result::Result<Self, ::artemis_server::Error> {
                let __artemis_object = ::artemis_server::input_object(__artemis_value, "Filter")?;
                ::core::result::Result::Ok(Self {
                    title_contains: ::artemis_server::input_field::<Option<String>>(__artemis_object, "Filter", "titleContains")?,
                    limit: ::artemis_server::input_field_or_else::<usize>(__artemis_object, "Filter", "limit", || 10)?,
                })
            }
        }
        #tracking
    };
    assert_eq!(norm(&out), norm(&expected));
}

#[test]
fn errors_keep_the_item_and_a_callable_registration() {
    let out = artemis_macros_impl::query(quote!(nmae = "x"), quote! { fn f(a: &str) -> i32 { 1 } })
        .to_string();
    assert!(out.contains("fn f (a : & str)"), "{out}");
    assert!(out.contains("fn register_f"), "{out}");
    assert!(
        out.contains("unknown argument `nmae` for #[query]"),
        "{out}"
    );
    assert!(
        out.contains("arguments are converted into owned values"),
        "{out}"
    );
    // No builder call is generated from a broken function.
    assert!(!out.contains(". query ("), "{out}");
}
