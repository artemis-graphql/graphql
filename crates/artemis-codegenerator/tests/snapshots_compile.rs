//! Every checked-in snapshot compiles (and, under `cargo clippy
//! --all-targets -- -D warnings`, passes the workspace lints with only the
//! generated code's documented allowances).

/// The `DateTime` the inventory snapshot maps its scalar to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime(pub i64);

impl artemis_server::FromValue for DateTime {
    fn from_value(value: &artemis_server::Value) -> Result<Self, artemis_server::Error> {
        i64::from_value(value).map(Self)
    }
}

impl artemis_server::IntoValue for DateTime {
    fn into_value(self) -> artemis_server::Value {
        artemis_server::Value::Int(self.0)
    }
}

/// The inventory snapshot's `DateTime` coercion.
pub mod datetime {
    use artemis_server::{Error, Value};

    /// Serialize (identity, for the compile test).
    pub fn serialize(value: &Value) -> Result<Value, Error> {
        Ok(value.clone())
    }

    /// Parse (identity, for the compile test).
    pub fn parse_value(value: &Value) -> Result<Value, Error> {
        Ok(value.clone())
    }
}

#[rustfmt::skip]
#[path = "snapshots/bench_runtime.rs"]
pub mod bench_runtime;
#[rustfmt::skip]
#[path = "snapshots/behaviour.rs"]
pub mod behaviour;
#[rustfmt::skip]
#[path = "snapshots/edge_cases.rs"]
pub mod edge_cases;
#[rustfmt::skip]
#[path = "snapshots/edge_cases_split.rs"]
pub mod edge_cases_split;
#[rustfmt::skip]
#[path = "snapshots/federation.rs"]
pub mod federation;
#[rustfmt::skip]
#[path = "snapshots/inventory.rs"]
pub mod inventory;
#[rustfmt::skip]
#[path = "snapshots/medium.rs"]
pub mod medium;
#[rustfmt::skip]
#[path = "snapshots/products.rs"]
pub mod products;
#[rustfmt::skip]
#[path = "snapshots/ui.rs"]
pub mod ui;
#[rustfmt::skip]
#[path = "snapshots/minimal.rs"]
pub mod minimal;
#[rustfmt::skip]
#[path = "snapshots/key_only.rs"]
pub mod key_only;
#[rustfmt::skip]
#[path = "snapshots/small.rs"]
pub mod small;

#[test]
fn snapshots_compile_and_register() {
    // A resolver-free schema registers without a resolvers value.
    let _ = edge_cases::register_schema;
    let _ = small::register_schema;
}
