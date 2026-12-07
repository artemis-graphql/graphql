//! Resolver errors and their mapping to GraphQL errors.
//!
//! Resolvers registered through [`crate::ServerBuilder`] return
//! [`Result<T, Error>`](Result). [`Error`] has two flavours:
//!
//! - **public** errors ([`Error::new`]) are meant for the client: their
//!   message and extensions are sent as they are;
//! - **internal** errors wrap any [`std::error::Error`] (`?` converts them
//!   automatically). Their text can contain implementation details (SQL,
//!   hostnames, file paths), so by default the client only sees
//!   `"Internal server error"` with `extensions.code =
//!   "INTERNAL_SERVER_ERROR"`.
//!
//! Internal errors are turned into GraphQL errors by the server's
//! [`ErrorPolicy`], which tries, for the error and then each error in its
//! [`source`](std::error::Error::source) chain:
//!
//! 1. [`FieldError`] and [`GraphQLError`] values (already GraphQL errors, so
//!    they stay public);
//! 2. the mappers registered with [`crate::ServerBuilder::map_error`] (for
//!    types implementing [`ToFieldError`]) and
//!    [`crate::ServerBuilder::error_mapper`] (a closure, for types you do not
//!    own);
//!
//! and otherwise reports the error to the
//! [`on_internal_error`](crate::ServerBuilder::on_internal_error) hook and
//! sends the generic message — or the error's `Display` text when
//! [`expose_internal_errors`](crate::ServerBuilder::expose_internal_errors) is
//! on (useful in development).

use std::any::TypeId;
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use artemis_core::{FieldError, GraphQLError, OrderedMap, Value};

/// Well-known values for `extensions.code`.
pub mod codes {
    /// An unexpected server-side failure (the default for internal errors).
    pub const INTERNAL_SERVER_ERROR: &str = "INTERNAL_SERVER_ERROR";
    /// The request's input (arguments, representations) is invalid.
    pub const BAD_USER_INPUT: &str = "BAD_USER_INPUT";
    /// The requested object does not exist.
    pub const NOT_FOUND: &str = "NOT_FOUND";
    /// The request is not authenticated.
    pub const UNAUTHENTICATED: &str = "UNAUTHENTICATED";
    /// The caller may not perform this operation.
    pub const FORBIDDEN: &str = "FORBIDDEN";
    /// The request exceeded its configured timeout and was aborted.
    pub const REQUEST_TIMEOUT: &str = artemis_core::REQUEST_TIMEOUT_CODE;
}

/// The message clients see for an unmapped internal error.
pub const INTERNAL_ERROR_MESSAGE: &str = "Internal server error";

/// `Result` with [`Error`] as the default error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error returned by a resolver, entity resolver, or scalar.
///
/// See [`ErrorPolicy`] for how errors reach clients.
///
/// `Error` deliberately does not implement [`std::error::Error`], so that
/// every `std::error::Error` converts into it with `?`.
pub struct Error {
    inner: Box<dyn ErrorInner>,
}

trait ErrorInner: Send + Sync {
    fn is_internal(&self) -> bool;
    fn as_std_error(&self) -> Option<&(dyn StdError + 'static)>;
    fn add_extension(&mut self, key: String, value: Value);
    fn message(&self) -> String;
    fn fmt_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    fn fmt_display(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    fn into_field_error(self: Box<Self>, policy: &ErrorPolicy) -> FieldError;
}

struct PublicError(FieldError);

impl ErrorInner for PublicError {
    fn is_internal(&self) -> bool {
        false
    }

    fn as_std_error(&self) -> Option<&(dyn StdError + 'static)> {
        None
    }

    fn add_extension(&mut self, key: String, value: Value) {
        self.0.extensions.insert(key, value);
    }

    fn message(&self) -> String {
        self.0.message.clone()
    }

    fn fmt_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Error::Public").field(&self.0).finish()
    }

    fn fmt_display(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }

    fn into_field_error(self: Box<Self>, _policy: &ErrorPolicy) -> FieldError {
        self.0
    }
}

struct InternalError<E> {
    error: E,
    extensions: Option<Box<OrderedMap<String, Value>>>,
}

impl<E: StdError + Send + Sync + 'static> ErrorInner for InternalError<E> {
    fn is_internal(&self) -> bool {
        true
    }

    fn as_std_error(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.error)
    }

    fn add_extension(&mut self, key: String, value: Value) {
        self.extensions
            .get_or_insert_with(|| Box::new(OrderedMap::new()))
            .insert(key, value);
    }

    fn message(&self) -> String {
        self.error.to_string()
    }

    fn fmt_debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let empty = OrderedMap::new();
        let extensions = self.extensions.as_deref().unwrap_or(&empty);
        f.debug_struct("Error::Internal")
            .field("error", &&self.error)
            .field("extensions", extensions)
            .finish()
    }

    fn fmt_display(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.error, f)
    }

    fn into_field_error(self: Box<Self>, policy: &ErrorPolicy) -> FieldError {
        let Self { error, extensions } = *self;
        let mut out = policy.map_internal(TypeId::of::<E>(), &error);
        if let Some(extensions) = extensions {
            for (k, v) in *extensions {
                out.extensions.insert(k, v);
            }
        }
        out
    }
}

impl Error {
    /// A public error: `message` is sent to the client.
    pub fn new(message: impl Into<String>) -> Self {
        Self::public(FieldError::new(message))
    }

    /// A public error from a prepared [`FieldError`].
    pub fn public(error: FieldError) -> Self {
        Self {
            inner: Box::new(PublicError(error)),
        }
    }

    /// An internal error. Its text is hidden from clients unless a mapper
    /// claims it or internal errors are exposed.
    #[inline]
    pub fn internal(error: impl StdError + Send + Sync + 'static) -> Self {
        Self {
            inner: Box::new(InternalError {
                error,
                extensions: None,
            }),
        }
    }

    /// An internal error from a message (hidden from clients like any
    /// internal error).
    pub fn internal_message(message: impl Into<String>) -> Self {
        Self::internal(MessageError(message.into()))
    }

    /// Set `extensions.code`.
    pub fn with_code(self, code: impl Into<String>) -> Self {
        self.with_extension("code", Value::String(code.into()))
    }

    /// Add an extension entry. On an internal error it is sent even when the
    /// message is hidden, and overrides what a mapper produced for that key.
    pub fn with_extension(mut self, key: impl Into<String>, value: Value) -> Self {
        self.inner.add_extension(key.into(), value);
        self
    }

    /// `true` for an internal error.
    pub fn is_internal(&self) -> bool {
        self.inner.is_internal()
    }

    /// The wrapped internal error, if it is an `E`.
    pub fn downcast_ref<E: StdError + 'static>(&self) -> Option<&E> {
        self.inner.as_std_error()?.downcast_ref::<E>()
    }

    /// The error text (for an internal error, the wrapped error's `Display`
    /// text — not what the client sees).
    pub fn message(&self) -> String {
        self.inner.message()
    }
}

impl<E: StdError + Send + Sync + 'static> From<E> for Error {
    #[inline]
    fn from(error: E) -> Self {
        Self::internal(error)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt_debug(f)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt_display(f)
    }
}

/// A plain-message internal error (see [`Error::internal_message`]).
#[derive(Debug, Clone)]
struct MessageError(String);

impl fmt::Display for MessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for MessageError {}

/// Implemented by your error types to choose their GraphQL representation.
///
/// Register the type with [`crate::ServerBuilder::map_error`]; resolvers can
/// then return it with `?` and clients see what `to_field_error` produces,
/// wherever it appears in the error's source chain.
///
/// ```
/// use artemis_core::{FieldError, Value};
/// use artemis_server::ToFieldError;
///
/// #[derive(Debug)]
/// enum ShopError {
///     OutOfStock(String),
/// }
/// # impl std::fmt::Display for ShopError {
/// #     fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{self:?}") }
/// # }
/// # impl std::error::Error for ShopError {}
///
/// impl ToFieldError for ShopError {
///     fn to_field_error(&self) -> FieldError {
///         match self {
///             ShopError::OutOfStock(sku) => FieldError::new(format!("{sku} is out of stock"))
///                 .with_extension("code", Value::from("OUT_OF_STOCK")),
///         }
///     }
/// }
/// ```
pub trait ToFieldError: StdError + Send + Sync + 'static {
    /// The GraphQL error clients see for `self`.
    fn to_field_error(&self) -> FieldError;
}

/// Context passed to the internal-error hook.
pub type InternalErrorHook = dyn Fn(&(dyn StdError + 'static)) + Send + Sync;

pub(crate) type MapperFn = dyn Fn(&(dyn StdError + 'static)) -> Option<FieldError> + Send + Sync;

#[derive(Clone)]
pub(crate) struct RegisteredMapper {
    pub(crate) type_id: TypeId,
    pub(crate) map: Arc<MapperFn>,
}

/// How a server turns [`Error`]s into GraphQL errors. Built by
/// [`crate::ServerBuilder`].
///
/// Public errors ([`Error::new`]) are sent as they are. For an internal
/// error, the policy tries the error and then each error in its
/// [`source`](std::error::Error::source) chain: [`FieldError`] and
/// [`GraphQLError`] values stay public, then the mappers registered with
/// [`crate::ServerBuilder::map_error`] and
/// [`crate::ServerBuilder::error_mapper`] apply. An error nothing claims
/// goes to [`crate::ServerBuilder::on_internal_error`] and reaches the
/// client as `"Internal server error"` (code `INTERNAL_SERVER_ERROR`),
/// unless [`crate::ServerBuilder::expose_internal_errors`] is on.
#[derive(Clone, Default)]
pub struct ErrorPolicy {
    mappers: Vec<RegisteredMapper>,
    expose_internal: bool,
    hook: Option<Arc<InternalErrorHook>>,
}

impl fmt::Debug for ErrorPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErrorPolicy")
            .field("mappers", &self.mappers.len())
            .field("expose_internal", &self.expose_internal)
            .field("hook", &self.hook.is_some())
            .finish()
    }
}

impl ErrorPolicy {
    pub(crate) fn new(
        mappers: Vec<RegisteredMapper>,
        expose_internal: bool,
        hook: Option<Arc<InternalErrorHook>>,
    ) -> Self {
        Self {
            mappers,
            expose_internal,
            hook,
        }
    }

    /// `true` if internal error messages are sent to clients.
    pub const fn exposes_internal_errors(&self) -> bool {
        self.expose_internal
    }

    /// Turn `error` into the [`FieldError`] clients see.
    pub fn map(&self, error: Error) -> FieldError {
        error.inner.into_field_error(self)
    }

    fn map_internal(&self, top_type_id: TypeId, error: &(dyn StdError + 'static)) -> FieldError {
        // Fast path for the top-level error using its stored `TypeId`: avoids
        // `downcast_ref` virtual calls on `FieldError`, `GraphQLError`, and
        // non-matching mappers.
        if top_type_id == TypeId::of::<FieldError>() {
            if let Some(fe) = error.downcast_ref::<FieldError>() {
                return fe.clone();
            }
        } else if top_type_id == TypeId::of::<GraphQLError>() {
            if let Some(ge) = error.downcast_ref::<GraphQLError>() {
                return FieldError {
                    message: ge.message.clone(),
                    extensions: ge.extensions.clone(),
                };
            }
        } else {
            for mapper in &self.mappers {
                if mapper.type_id == top_type_id
                    && let Some(fe) = (mapper.map)(error)
                {
                    return fe;
                }
            }
        }

        let mut current = error.source();
        while let Some(e) = current {
            if let Some(fe) = e.downcast_ref::<FieldError>() {
                return fe.clone();
            }
            if let Some(ge) = e.downcast_ref::<GraphQLError>() {
                return FieldError {
                    message: ge.message.clone(),
                    extensions: ge.extensions.clone(),
                };
            }
            for mapper in &self.mappers {
                if let Some(fe) = (mapper.map)(e) {
                    return fe;
                }
            }
            current = e.source();
        }
        if let Some(hook) = &self.hook {
            hook(error);
        }
        let message = if self.expose_internal {
            error.to_string()
        } else {
            INTERNAL_ERROR_MESSAGE.to_owned()
        };
        FieldError::new(message).with_extension(
            "code",
            Value::String(codes::INTERNAL_SERVER_ERROR.to_owned()),
        )
    }
}

/// A mapper for `E` built from a closure.
pub(crate) fn mapper_for<E, F>(f: F) -> RegisteredMapper
where
    E: StdError + 'static,
    F: Fn(&E) -> FieldError + Send + Sync + 'static,
{
    RegisteredMapper {
        type_id: TypeId::of::<E>(),
        map: Arc::new(move |e: &(dyn StdError + 'static)| e.downcast_ref::<E>().map(&f)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Db(&'static str);

    impl fmt::Display for Db {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "db: {}", self.0)
        }
    }

    impl StdError for Db {}

    #[derive(Debug)]
    struct Wrapper(Db);

    impl fmt::Display for Wrapper {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("wrapper")
        }
    }

    impl StdError for Wrapper {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&self.0)
        }
    }

    fn code(e: &FieldError) -> Option<&str> {
        e.extensions.get("code").and_then(Value::as_str)
    }

    #[test]
    fn internal_errors_are_hidden_by_default() {
        let fe = ErrorPolicy::default().map(Error::from(Db("password=hunter2")));
        assert_eq!(fe.message, INTERNAL_ERROR_MESSAGE);
        assert_eq!(code(&fe), Some(codes::INTERNAL_SERVER_ERROR));
    }

    #[test]
    fn internal_errors_can_be_exposed() {
        let policy = ErrorPolicy::new(Vec::new(), true, None);
        assert_eq!(policy.map(Error::from(Db("x"))).message, "db: x");
    }

    #[test]
    fn mappers_see_the_source_chain() {
        let policy = ErrorPolicy::new(
            vec![mapper_for(|e: &Db| {
                FieldError::new(format!("mapped {}", e.0))
            })],
            false,
            None,
        );
        assert_eq!(
            policy.map(Error::from(Wrapper(Db("y")))).message,
            "mapped y"
        );
    }

    #[test]
    fn field_errors_stay_public_through_question_mark() {
        let err: Error = FieldError::new("bad id")
            .with_extension("code", Value::from("BAD_USER_INPUT"))
            .into();
        assert!(err.is_internal());
        let fe = ErrorPolicy::default().map(err);
        assert_eq!(fe.message, "bad id");
        assert_eq!(code(&fe), Some("BAD_USER_INPUT"));
    }

    #[test]
    fn extensions_survive_hidden_messages() {
        let fe = ErrorPolicy::default().map(
            Error::internal_message("secret").with_extension("retryable", Value::Boolean(true)),
        );
        assert_eq!(fe.message, INTERNAL_ERROR_MESSAGE);
        assert_eq!(fe.extensions.get("retryable"), Some(&Value::Boolean(true)));
    }

    #[test]
    fn public_errors_pass_through() {
        let fe = ErrorPolicy::default().map(Error::new("nope").with_code(codes::NOT_FOUND));
        assert_eq!(fe.message, "nope");
        assert_eq!(code(&fe), Some(codes::NOT_FOUND));
    }

    #[test]
    fn hook_sees_unmapped_errors_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let seen = Arc::new(AtomicUsize::new(0));
        let s = Arc::clone(&seen);
        let policy = ErrorPolicy::new(
            Vec::new(),
            false,
            Some(Arc::new(move |_: &(dyn StdError + 'static)| {
                s.fetch_add(1, Ordering::SeqCst);
            })),
        );
        policy.map(Error::new("public"));
        policy.map(Error::from(FieldError::new("field")));
        policy.map(Error::from(Db("z")));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }
}
