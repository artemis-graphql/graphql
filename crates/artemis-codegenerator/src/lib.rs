//! Build-script code generation for `artemis-server` (the DGS codegen
//! analog).

mod config;
mod emit;
mod error;
mod generator;
mod model;
pub mod naming;
mod paths;
mod plan;
mod source;
mod writer;

pub use config::{Config, Layout, ScalarType};
pub use error::{CodegenError, Diagnostic, Location};
pub use generator::{DEFAULT_MODULE, DEFAULT_OUT_FILE, Generated, Generator};
