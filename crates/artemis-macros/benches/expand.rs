#![allow(missing_docs)]

//! Expansion cost of the macros, measured on `proc_macro2` token streams
//! through `artemis-macros-impl` (the code the proc-macro entry points
//! call), so it runs outside rustc:
//!
//! - `resolvers/{small,large}`: a `#[resolvers]` block with 4 and 40
//!   methods (sync, async, data, loaders, parents, entities)
//! - `function/*`: a free `#[query]` and the three `#[entity]` forms
//! - `derive/*`: `InputObject`, `Enum` and `Scalar`
//! - each of the above `+ sdl`: the same input checked against
//!   `tests/fixtures/library.graphql` (the parsed schema is cached per
//!   file, as it is within one rustc process; `sdl/parse` is the cost of
//!   the first load)
//!
//! Whole-crate compile time is measured with `cargo build --timings`; see
//! `benches/README.md`.
//!
//! Run with: `cargo bench -p artemis-macros --bench expand`

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};

const SCHEMA: &str = "tests/fixtures/library.graphql";

fn small_block() -> TokenStream {
    quote! {
        impl Library {
            #[query]
            fn book(id: String, #[data] shelf: &Shelf) -> Option<Value> { todo!() }
            #[query]
            async fn books(first: i64, genre: Option<Genre>, filter: Option<BookFilter>, #[data] shelf: Arc<Shelf>) -> Result<Vec<Value>, Error> { todo!() }
            #[resolver(Book)]
            fn author(#[parent("authorId")] id: String) -> Value { todo!() }
            #[entity(Book)]
            fn book_ref(id: String, #[data] shelf: &Shelf) -> Option<Value> { todo!() }
        }
    }
}

/// 40 methods over 10 object types (not SDL-checked: the fixture schema
/// has no such fields).
fn large_block() -> TokenStream {
    let methods = (0..10).map(|t| {
        let ty = format_ident!("Type{t}");
        let (a, b, c, d) = (
            format_ident!("field_a{t}"),
            format_ident!("field_b{t}"),
            format_ident!("field_c{t}"),
            format_ident!("root{t}"),
        );
        quote! {
            #[resolver(#ty)]
            fn #a(#[parent("id")] id: String, #[data] store: &Store) -> Option<Value> { todo!() }
            #[resolver(#ty)]
            async fn #b(#[parent("ownerId")] owner: String, owners: DataLoader<String, OwnerLoader>) -> Result<Value, Error> { todo!() }
            #[resolver(#ty, name = "renamedC")]
            fn #c(first: Option<i32>, after: Option<String>, ctx: &Ctx<'_>) -> Result<Vec<Value>, Error> { todo!() }
            #[query]
            async fn #d(id: String, #[data] store: Arc<Store>) -> Result<Option<Value>, Error> { todo!() }
        }
    });
    quote! { impl Big { #(#methods)* } }
}

fn bench_resolvers(c: &mut Criterion) {
    let mut group = c.benchmark_group("resolvers");
    let small = small_block();
    let large = large_block();
    group.bench_function("small", |b| {
        b.iter(|| black_box(artemis_macros_impl::resolvers(quote!(), small.clone())));
    });
    group.bench_function("small + sdl", |b| {
        b.iter(|| {
            black_box(artemis_macros_impl::resolvers(
                quote!(schema = #SCHEMA),
                small.clone(),
            ))
        });
    });
    group.bench_function("large (40 methods)", |b| {
        b.iter(|| black_box(artemis_macros_impl::resolvers(quote!(), large.clone())));
    });
    group.finish();
}

fn bench_functions(c: &mut Criterion) {
    let mut group = c.benchmark_group("function");
    let query = quote! {
        async fn books(first: i64, genre: Option<Genre>, filter: Option<BookFilter>, #[data] shelf: Arc<Shelf>) -> Result<Vec<Value>, Error> { todo!() }
    };
    group.bench_function("query", |b| {
        b.iter(|| black_box(artemis_macros_impl::query(quote!(), query.clone())));
    });
    group.bench_function("query + sdl", |b| {
        b.iter(|| {
            black_box(artemis_macros_impl::query(
                quote!(schema = #SCHEMA),
                query.clone(),
            ))
        });
    });
    let single = quote! { fn author_ref(id: String) -> Value { todo!() } };
    let batch = quote! {
        async fn authors(reps: Vec<Representation>, #[data] store: &Store) -> Result<Vec<Option<Value>>, Error> { todo!() }
    };
    let loader = quote! { fn author_key(id: String) -> String { id } };
    for (name, attr, item) in [
        ("entity single", quote!(Author), &single),
        (
            "entity single + sdl",
            quote!(Author, schema = #SCHEMA),
            &single,
        ),
        ("entity batch", quote!(Author, batch), &batch),
        (
            "entity loader",
            quote!(Author, loader = AuthorLoader),
            &loader,
        ),
    ] {
        group.bench_function(name, |b| {
            b.iter(|| black_box(artemis_macros_impl::entity(attr.clone(), item.clone())));
        });
    }
    group.finish();
}

fn bench_derives(c: &mut Criterion) {
    let mut group = c.benchmark_group("derive");
    let cases = [
        (
            "input object",
            artemis_macros_impl::derive_input_object as fn(TokenStream) -> TokenStream,
            quote! {
                struct BookInput {
                    title: String,
                    genre: Genre,
                    published: Option<DateTime>,
                    #[graphql(default = 100)]
                    pages: i32,
                }
            },
        ),
        (
            "enum",
            artemis_macros_impl::derive_enum,
            quote! { enum Genre { ScienceFiction, Poetry, #[graphql(name = "HISTORY")] Past } },
        ),
        (
            "scalar",
            artemis_macros_impl::derive_scalar,
            quote! {
                #[graphql(serialize = datetime::serialize, parse = datetime::parse)]
                struct DateTime(i64);
            },
        ),
    ];
    for (name, derive, item) in &cases {
        group.bench_function(*name, |b| {
            b.iter(|| black_box(derive(item.clone())));
        });
    }
    let checked = quote! {
        #[graphql(schema = #SCHEMA)]
        struct BookInput { title: String, genre: Genre, published: Option<DateTime>, pages: i32 }
    };
    group.bench_function("input object + sdl", |b| {
        b.iter(|| black_box(artemis_macros_impl::derive_input_object(checked.clone())));
    });
    group.finish();
}

fn bench_sdl_parse(c: &mut Criterion) {
    let sdl =
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(SCHEMA))
            .unwrap();
    c.bench_function("sdl/parse", |b| {
        b.iter(|| {
            black_box(artemis_macros_impl::sdl::SchemaIndex::parse(&[(
                SCHEMA, &sdl,
            )]))
        });
    });
}

/// Every benchmarked input must expand without errors, or the numbers
/// would measure the error path.
fn assert_clean(out: &TokenStream, what: &str) {
    let text = out.to_string();
    assert!(!text.contains("compile_error"), "{what}: {text}");
}

fn sanity() {
    // Expansion resolves `schema` relative to CARGO_MANIFEST_DIR, which
    // `cargo bench` sets to this crate.
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "run through `cargo bench`"
    );
    assert_clean(
        &artemis_macros_impl::resolvers(quote!(schema = #SCHEMA), small_block()),
        "small + sdl",
    );
    assert_clean(
        &artemis_macros_impl::resolvers(quote!(), large_block()),
        "large",
    );
}

fn bench_all(c: &mut Criterion) {
    sanity();
    bench_resolvers(c);
    bench_functions(c);
    bench_derives(c);
    bench_sdl_parse(c);
}

criterion_group!(benches, bench_all);
criterion_main!(benches);
