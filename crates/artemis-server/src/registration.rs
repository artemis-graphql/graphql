//! [`Registration`]: a group of registrations applied to a builder in one
//! call.

use crate::builder::ServerBuilder;

/// Something that adds registrations to a [`ServerBuilder`]: resolvers,
/// entity resolvers, scalars, loaders, application data — anything the
/// builder accepts.
///
/// [`ServerBuilder::register`] applies one. It lets a module expose
/// everything it defines as a single value instead of a list of builder
/// calls the application must repeat. It is implemented for:
///
/// - closures and functions `FnOnce(ServerBuilder) -> ServerBuilder`;
/// - `Option<R>` (registers `R` when `Some`);
/// - tuples of up to twelve registrations (applied in order);
/// - the types `artemis-schema-first`'s `#[resolvers]` attribute is put on.
///
/// ```
/// use artemis_server::{Registration, Server, ServerBuilder};
///
/// /// The greeting module's resolvers.
/// fn greetings(builder: ServerBuilder) -> ServerBuilder {
///     builder
///         .query("hello", |_ctx| Ok("Hello!"))
///         .query("bye", |_ctx| Ok("Bye!"))
/// }
///
/// /// A registration with configuration.
/// struct Answer(i64);
///
/// impl Registration for Answer {
///     fn register(self, builder: ServerBuilder) -> ServerBuilder {
///         builder.query("answer", move |_ctx| Ok(self.0))
///     }
/// }
///
/// let server = Server::builder()
///     .sdl("type Query { hello: String! bye: String! answer: Int! }")
///     .register((greetings, Answer(42)))
///     .build()
///     .unwrap();
/// ```
pub trait Registration {
    /// Add this registration's items to `builder`.
    fn register(self, builder: ServerBuilder) -> ServerBuilder;
}

impl<F> Registration for F
where
    F: FnOnce(ServerBuilder) -> ServerBuilder,
{
    #[inline]
    fn register(self, builder: ServerBuilder) -> ServerBuilder {
        self(builder)
    }
}

impl<R: Registration> Registration for Option<R> {
    #[inline]
    fn register(self, builder: ServerBuilder) -> ServerBuilder {
        match self {
            Some(r) => r.register(builder),
            None => builder,
        }
    }
}

macro_rules! tuple_registration {
    ($($name:ident),+) => {
        impl<$($name: Registration),+> Registration for ($($name,)+) {
            #[inline]
            #[allow(non_snake_case)]
            fn register(self, builder: ServerBuilder) -> ServerBuilder {
                let ($($name,)+) = self;
                $(let builder = $name.register(builder);)+
                builder
            }
        }
    };
}

tuple_registration!(A);
tuple_registration!(A, B);
tuple_registration!(A, B, C);
tuple_registration!(A, B, C, D);
tuple_registration!(A, B, C, D, E);
tuple_registration!(A, B, C, D, E, F);
tuple_registration!(A, B, C, D, E, F, G);
tuple_registration!(A, B, C, D, E, F, G, H);
tuple_registration!(A, B, C, D, E, F, G, H, I);
tuple_registration!(A, B, C, D, E, F, G, H, I, J);
tuple_registration!(A, B, C, D, E, F, G, H, I, J, K);
tuple_registration!(A, B, C, D, E, F, G, H, I, J, K, L);
