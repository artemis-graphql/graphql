//! Proc macros for `artemis-code-first`: `#[object]`, `SimpleObject`,
//! `InputObject`, `Enum`, `Union`, `Interface`, and `Scalar`.
//!
//! Depend on `artemis-code-first` instead of this crate directly; it
//! re-exports every macro here under its default `macros` feature.

use proc_macro::TokenStream;

/// Define a GraphQL object type, complex object augmentation, object
/// extension, or subscription root on an inherent `impl` block.
#[proc_macro_attribute]
pub fn object(attr: TokenStream, item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::object(attr.into(), item.into()).into()
}

/// Derive a GraphQL object type (`IntoValue`, `GraphQLType`, `OutputType`, and
/// `FromValue` when no field is skipped) from a named-field struct.
#[proc_macro_derive(SimpleObject, attributes(graphql))]
pub fn derive_simple_object(item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::derive_simple_object(item.into()).into()
}

/// Derive a GraphQL input object type (`FromValue`, `GraphQLType`, `InputType`)
/// from a named-field struct.
#[proc_macro_derive(InputObject, attributes(graphql))]
pub fn derive_input_object(item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::derive_input_object(item.into()).into()
}

/// Derive a GraphQL enum type (`FromValue`, `IntoValue`, `GraphQLType`,
/// `InputType`, `OutputType`) from a unit-variant enum.
#[proc_macro_derive(Enum, attributes(graphql))]
pub fn derive_enum(item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::derive_enum(item.into()).into()
}

/// Derive a GraphQL union type (`IntoValue`, `GraphQLType`, `OutputType`) from
/// an enum of single-field tuple variants.
#[proc_macro_derive(Union, attributes(graphql))]
pub fn derive_union(item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::derive_union(item.into()).into()
}

/// Derive a GraphQL interface type (`IntoValue`, `GraphQLType`, `OutputType`)
/// from an enum of single-field tuple variants implementing the interface.
#[proc_macro_derive(Interface, attributes(graphql))]
pub fn derive_interface(item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::derive_interface(item.into()).into()
}

/// Derive a custom GraphQL scalar type (`FromValue`, `IntoValue`,
/// `GraphQLType`, `InputType`, `OutputType`) and automatic coercer
/// registration from a newtype tuple struct.
#[proc_macro_derive(Scalar, attributes(graphql))]
pub fn derive_scalar(item: TokenStream) -> TokenStream {
    artemis_macros_impl::code_first::derive_scalar(item.into()).into()
}
