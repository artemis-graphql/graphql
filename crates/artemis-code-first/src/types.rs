//! Core code-first traits (`GraphQLType`, `OutputType`, `InputType`,
//! `ObjectType`, `ComplexObject`, `ObjectExtension`, `SubscriptionType`) and
//! implementations for Rust primitives and standard containers.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::Arc;

use artemis_server::{
    AsFieldValue, Error, FromValue, IntoResolveOutput, IntoValue, ObjectField, TakeFieldValue,
    TypedObject, Value, WithLocal,
};

use crate::ast_util::TypeRef;
use crate::registry::TypeRegistry;

/// A Rust type that corresponds to a GraphQL type reference.
///
/// Built-in scalars (`String`, `bool`, integers, floats, [`crate::Id`]) and
/// container wrappers (`Option<T>`, `Vec<T>`, `Box<T>`, `Arc<T>`, `&T`)
/// implement this trait out of the box. User-defined types implement it
/// manually or through the `SimpleObject`, `InputObject`, `Enum`, `Union`,
/// `Interface`, `Scalar`, and `#[object]` macros.
pub trait GraphQLType {
    /// The named GraphQL type (for example `"String"`, `"ID"`, `"Product"`).
    fn type_name() -> Cow<'static, str>;

    /// The full GraphQL type reference, including list and non-null wrappers.
    ///
    /// Defaults to non-null `Self::type_name()` (e.g. `Product!`). `Option<T>`
    /// unwraps the outer `!` and `Vec<T>` wraps `[T]!`.
    fn type_ref() -> TypeRef {
        TypeRef::non_null(TypeRef::named(Self::type_name()))
    }

    /// Register this type's GraphQL definition (and any transitively
    /// referenced types, resolvers, scalars, or entities) into `registry`.
    fn register(registry: &mut TypeRegistry);
}

/// A GraphQL type that may appear in output positions (object field return
/// types, subscription event types, union/interface members).
pub trait OutputType: GraphQLType + IntoValue {}

/// A Rust return type that may be returned from a field, subscription, or
/// `@stream` resolver.
///
/// Every [`OutputType`] is a [`ResolverOutput`], as is [`WithLocal<T>`] and
/// common `Option` / `Vec` combinations containing [`WithLocal<T>`] so
/// resolvers can attach subtree-scoped [`artemis_server::LocalContext`]
/// without leaking [`WithLocal`] into the generated GraphQL schema.
pub trait ResolverOutput: GraphQLType + IntoResolveOutput {}

impl<T: OutputType> ResolverOutput for T {}

/// A GraphQL type that may appear in input positions (field arguments, input
/// object fields).
pub trait InputType: GraphQLType + FromValue {}

/// Register an [`OutputType`] into `registry` (statically checking the
/// `OutputType` bound).
#[inline]
pub fn register_output<T: OutputType>(registry: &mut TypeRegistry) {
    T::register(registry);
}

/// Return the [`TypeRef`] of an [`OutputType`] (statically checking the
/// `OutputType` bound).
#[inline]
pub fn output_type_ref<T: OutputType>() -> TypeRef {
    T::type_ref()
}

/// Register a [`ResolverOutput`] into `registry` (statically checking the
/// `ResolverOutput` bound).
#[inline]
pub fn register_resolver_output<T: ResolverOutput>(registry: &mut TypeRegistry) {
    T::register(registry);
}

/// Return the [`TypeRef`] of a [`ResolverOutput`] (statically checking the
/// `ResolverOutput` bound).
#[inline]
pub fn resolver_output_type_ref<T: ResolverOutput>() -> TypeRef {
    T::type_ref()
}

/// Register an [`InputType`] into `registry` (statically checking the
/// `InputType` bound).
#[inline]
pub fn register_input<T: InputType>(registry: &mut TypeRegistry) {
    T::register(registry);
}

/// Return the [`TypeRef`] of an [`InputType`] (statically checking the
/// `InputType` bound).
#[inline]
pub fn input_type_ref<T: InputType>() -> TypeRef {
    T::type_ref()
}

/// A GraphQL object type whose fields (and optional federation entity
/// resolvers) are registered via an instance of `Self` (for example `Query`,
/// `Mutation`, or any `#[object] impl MyType`).
pub trait ObjectType: GraphQLType {
    /// Register this object's type definition and its field/entity resolvers
    /// into `registry`.
    fn register_object(self, registry: &mut TypeRegistry);
}

/// Additional computed fields and/or federation entity resolvers attached to a
/// `#[derive(SimpleObject)]` type via `#[object(complex)]`.
pub trait ComplexObject: GraphQLType {
    /// Append computed field definitions and register their resolvers/entities
    /// onto `Self::type_name()` in `registry`.
    fn register_complex(registry: &mut TypeRegistry);
}

/// A GraphQL `extend type` definition registered via `#[object(extends)]`.
///
/// Useful in hybrid subgraphs to extend an object type defined in a
/// `.graphql` SDL file (such as `extend type Query` or `extend type Product`)
/// with code-first fields and resolvers.
pub trait ObjectExtension {
    /// The GraphQL object type being extended (for example `"Query"`).
    fn target_type_name() -> Cow<'static, str>;

    /// Emit the `extend type` AST node and register its field/entity resolvers
    /// into `registry`.
    fn register_extension(self, registry: &mut TypeRegistry);
}

/// A GraphQL `Subscription` root object type registered via
/// `#[object(subscription)]`.
pub trait SubscriptionType: GraphQLType {
    /// Register the subscription root object definition and subscribe
    /// resolvers into `registry`.
    fn register_subscription(self, registry: &mut TypeRegistry);
}

/// Helper trait for extracting the GraphQL output type from a `Stream::Item`
/// (either an infallible `T: ResolverOutput` or a fallible `Result<T, E>`).
pub trait StreamItemOutput {
    /// The GraphQL type reference of one yielded item.
    fn item_type_ref() -> TypeRef;

    /// Register the yielded item's GraphQL type into `registry`.
    fn register_item(registry: &mut TypeRegistry);
}

impl<T: ResolverOutput> StreamItemOutput for T {
    fn item_type_ref() -> TypeRef {
        T::type_ref()
    }

    fn register_item(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

impl<T: ResolverOutput, E> StreamItemOutput for Result<T, E> {
    fn item_type_ref() -> TypeRef {
        T::type_ref()
    }

    fn register_item(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

/// Marker trait for a GraphQL type defined outside code-first (for example in
/// a `.graphql` SDL file in a hybrid subgraph).
///
/// Pair with [`External`] (or the [`crate::define_external_type!`] macro) to
/// reference an SDL-defined type from code-first arguments or return types
/// without emitting a duplicate type definition.
pub trait ExternalType {
    /// The exact GraphQL type name defined in the external SDL.
    const NAME: &'static str;
}

/// A wrapper around [`Value`] typed as an SDL-defined [`ExternalType`].
///
/// [`GraphQLType::register`] is a no-op because the type is defined in SDL.
#[derive(Debug, Clone, PartialEq)]
pub struct External<T: ExternalType>(pub Value, PhantomData<fn() -> T>);

impl<T: ExternalType> External<T> {
    /// Wrap a [`Value`] as an external GraphQL type `T`.
    #[inline]
    pub const fn new(value: Value) -> Self {
        Self(value, PhantomData)
    }

    /// Borrow the underlying [`Value`].
    #[inline]
    pub const fn as_value(&self) -> &Value {
        &self.0
    }

    /// Consume the wrapper and return the inner [`Value`].
    #[inline]
    pub fn into_inner(self) -> Value {
        self.0
    }
}

impl<T: ExternalType> From<Value> for External<T> {
    #[inline]
    fn from(value: Value) -> Self {
        Self::new(value)
    }
}

impl<T: ExternalType> FromValue for External<T> {
    #[inline]
    fn from_value(value: &Value) -> Result<Self, Error> {
        Ok(Self::new(value.clone()))
    }
}

impl<T: ExternalType> IntoValue for External<T> {
    #[inline]
    fn into_value(self) -> Value {
        self.0
    }
}

impl<T: ExternalType> AsFieldValue for External<T> {
    #[inline]
    fn as_field_value(&self) -> ObjectField<'_> {
        ObjectField::Value(&self.0)
    }
}

impl<T: ExternalType> TakeFieldValue for External<T> {
    #[inline]
    fn take_field_value(&mut self) -> Value {
        std::mem::replace(&mut self.0, Value::Null)
    }
}

impl<T: ExternalType> GraphQLType for External<T> {
    fn type_name() -> Cow<'static, str> {
        Cow::Borrowed(T::NAME)
    }

    fn register(_registry: &mut TypeRegistry) {}
}

impl<T: ExternalType> OutputType for External<T> {}

impl<T: ExternalType> InputType for External<T> {}

/// Declare a marker type for referencing an SDL-defined GraphQL type from
/// code-first resolvers in a hybrid subgraph.
///
/// ```
/// use artemis_code_first::{External, define_external_type};
///
/// define_external_type!(pub LegacyUser);
/// define_external_type!(pub LegacyOrder = "Order");
///
/// fn _example(_: External<LegacyUser>, _: External<LegacyOrder>) {}
/// ```
#[macro_export]
macro_rules! define_external_type {
    ($vis:vis $ident:ident) => {
        $crate::define_external_type!($vis $ident = stringify!($ident));
    };
    ($vis:vis $ident:ident = $name:expr) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        $vis struct $ident;

        impl $crate::ExternalType for $ident {
            const NAME: &'static str = $name;
        }
    };
}

// ---------------------------------------------------------------------------
// Built-in GraphQL scalars
// ---------------------------------------------------------------------------

macro_rules! impl_builtin_scalar {
    ($ty:ty => $gql:literal) => {
        impl GraphQLType for $ty {
            fn type_name() -> Cow<'static, str> {
                Cow::Borrowed($gql)
            }

            fn register(_registry: &mut TypeRegistry) {}
        }

        impl OutputType for $ty {}
        impl InputType for $ty {}
    };
}

impl_builtin_scalar!(bool => "Boolean");
impl_builtin_scalar!(i32 => "Int");
impl_builtin_scalar!(i64 => "Int");
impl_builtin_scalar!(u32 => "Int");
impl_builtin_scalar!(u64 => "Int");
impl_builtin_scalar!(usize => "Int");
impl_builtin_scalar!(f64 => "Float");
impl_builtin_scalar!(String => "String");
impl_builtin_scalar!(artemis_server::Id => "ID");

impl GraphQLType for &str {
    fn type_name() -> Cow<'static, str> {
        Cow::Borrowed("String")
    }

    fn register(_registry: &mut TypeRegistry) {}
}

impl OutputType for &str {}

// ---------------------------------------------------------------------------
// Built-in wrappers: Option, Vec, Box, Arc, &T
// ---------------------------------------------------------------------------

impl<T: GraphQLType> GraphQLType for Option<T> {
    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn type_ref() -> TypeRef {
        T::type_ref().nullable()
    }

    fn register(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

impl<T: OutputType> OutputType for Option<T> {}
impl<T: InputType> InputType for Option<T> {}

impl<T: GraphQLType> GraphQLType for Vec<T> {
    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn type_ref() -> TypeRef {
        TypeRef::non_null(TypeRef::list(T::type_ref()))
    }

    fn register(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

impl<T: OutputType> OutputType for Vec<T> {}
impl<T: InputType> InputType for Vec<T> {}

impl<T: GraphQLType> GraphQLType for Box<T> {
    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn type_ref() -> TypeRef {
        T::type_ref()
    }

    fn register(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

impl<T: OutputType> OutputType for Box<T> where Box<T>: IntoValue {}
impl<T: InputType> InputType for Box<T> where Box<T>: FromValue {}

impl<T: GraphQLType> GraphQLType for Arc<T> {
    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn type_ref() -> TypeRef {
        T::type_ref()
    }

    fn register(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

impl<T: OutputType + TypedObject + 'static> OutputType for Arc<T> {}

impl<T: GraphQLType> GraphQLType for WithLocal<T> {
    fn type_name() -> Cow<'static, str> {
        T::type_name()
    }

    fn type_ref() -> TypeRef {
        T::type_ref()
    }

    fn register(registry: &mut TypeRegistry) {
        T::register(registry);
    }
}

impl<T: ResolverOutput> ResolverOutput for WithLocal<T> {}
impl<T: ResolverOutput> ResolverOutput for Option<WithLocal<T>> {}
impl<T: ResolverOutput> ResolverOutput for Vec<WithLocal<T>> {}
impl<T: ResolverOutput> ResolverOutput for Option<Vec<WithLocal<T>>> {}
impl<T: ResolverOutput> ResolverOutput for Vec<Option<WithLocal<T>>> {}
impl<T: ResolverOutput> ResolverOutput for Option<Vec<Option<WithLocal<T>>>> {}
impl<T: ResolverOutput> ResolverOutput for Vec<Vec<WithLocal<T>>> {}
impl<T: ResolverOutput> ResolverOutput for Option<Vec<Vec<WithLocal<T>>>> {}
