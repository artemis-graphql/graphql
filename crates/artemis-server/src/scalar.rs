//! Custom scalar implementations built from closures.

use std::sync::Arc;

use artemis_core::{FieldError, ScalarCoercer, Value};

use crate::context::Shared;
use crate::error::Error;

/// A [`ScalarCoercer`] from two closures (see
/// [`crate::ServerBuilder::scalar_fn`]): `serialize` turns a resolver's
/// value into the wire representation, `parse` validates and converts
/// client input (variables and, through them, literals).
pub(crate) struct FnScalar<S, P> {
    pub(crate) serialize: S,
    pub(crate) parse: P,
    pub(crate) shared: Arc<Shared>,
}

impl<S, P> ScalarCoercer for FnScalar<S, P>
where
    S: Fn(&Value) -> Result<Value, Error> + Send + Sync,
    P: Fn(&Value) -> Result<Value, Error> + Send + Sync,
{
    fn serialize(&self, value: &Value) -> Result<Value, FieldError> {
        (self.serialize)(value).map_err(|e| self.shared.policy.map(e))
    }

    fn parse_value(&self, value: &Value) -> Result<Value, FieldError> {
        (self.parse)(value).map_err(|e| self.shared.policy.map(e))
    }
}
