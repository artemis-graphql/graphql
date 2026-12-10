//! Errors of the code generator: every problem found, each with its
//! location and, where something can be configured, what to configure.

use std::fmt;
use std::sync::Arc;

/// Where a [`Diagnostic`] points: an SDL source and a 1-based line and
/// column, or the build configuration.
///
/// ```
/// use artemis_codegenerator::{Generator, Location};
///
/// let err = Generator::new().schema_str("s.graphql", "type Query {\n  a: Nope\n}").render().unwrap_err();
/// assert_eq!(
///     err.diagnostics[0].location,
///     Location::Sdl { source: "s.graphql".into(), line: 2, column: 6 }
/// );
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A position in an SDL source (a file path, or the name given to an
    /// in-memory source).
    Sdl {
        /// The source's name.
        source: String,
        /// 1-based line.
        line: usize,
        /// 1-based column.
        column: usize,
    },
    /// An SDL source as a whole (a file that cannot be read).
    Source(String),
    /// The generator or [`Config`](crate::Config) (for example, an invalid
    /// or conflicting option, or missing build-script environment).
    Config,
    /// The output (a file that cannot be written).
    Output(String),
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sdl {
                source,
                line,
                column,
            } => write!(f, "{source}:{line}:{column}"),
            Self::Source(source) => f.write_str(source),
            Self::Config => f.write_str("codegen config"),
            Self::Output(path) => f.write_str(path),
        }
    }
}

/// One problem: where, what, and (when there is one) how to fix it.
///
/// ```
/// use artemis_codegenerator::Generator;
///
/// let err = Generator::new().schema_str("s.graphql", "type Query { a: Strng }").render().unwrap_err();
/// let d = &err.diagnostics[0];
/// assert_eq!(d.message, "`Query.a` refers to unknown type `Strng`");
/// assert_eq!(d.help.as_deref(), Some("did you mean `String`?"));
/// assert_eq!(d.to_string(), "s.graphql:1:17: `Query.a` refers to unknown type `Strng`\n  help: did you mean `String`?");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// Where the problem is.
    pub location: Location,
    /// What is wrong.
    pub message: String,
    /// How to fix it (for example, the configuration to add).
    pub help: Option<String>,
}

impl Diagnostic {
    pub(crate) fn new(location: Location, message: impl Into<String>) -> Self {
        Self {
            location,
            message: message.into(),
            help: None,
        }
    }

    pub(crate) fn config(message: impl Into<String>) -> Self {
        Self::new(Location::Config, message)
    }

    pub(crate) fn help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.location, self.message)?;
        if let Some(help) = &self.help {
            write!(f, "\n  help: {help}")?;
        }
        Ok(())
    }
}

/// Code generation failed: every [`Diagnostic`] found, in source order.
///
/// Its `Debug` output is the same readable report as `Display`, so a build
/// script can return it from `main` (`fn main() -> Result<(),
/// CodegenError>`) and Cargo shows the report, not a struct dump.
///
/// ```
/// use artemis_codegenerator::Generator;
///
/// let err = Generator::new()
///     .schema_str("schema.graphql", "scalar DateTime\ntype Query { now: DateTime }")
///     .render()
///     .unwrap_err();
/// assert_eq!(
///     err.to_string(),
///     "artemis-codegenerator found 1 problem:\n\
///      schema.graphql:1:8: custom scalar `DateTime` has no Rust type\n  \
///      help: configure one: `Config::scalar(\"DateTime\", ScalarType::new(\"path::to::Type\"))` \
///      (`artemis_server::Value` passes any value through)\n"
/// );
/// ```
#[derive(Clone)]
pub struct CodegenError {
    /// Every problem found.
    pub diagnostics: Vec<Diagnostic>,
    source: Option<Arc<std::io::Error>>,
}

impl PartialEq for CodegenError {
    fn eq(&self, other: &Self) -> bool {
        self.diagnostics == other.diagnostics
            && self.source.as_ref().map(|e| e.kind()) == other.source.as_ref().map(|e| e.kind())
    }
}

impl Eq for CodegenError {}

impl CodegenError {
    pub(crate) fn new(diagnostics: Vec<Diagnostic>) -> Self {
        Self {
            diagnostics,
            source: None,
        }
    }

    pub(crate) fn with_source(diagnostics: Vec<Diagnostic>, source: std::io::Error) -> Self {
        Self {
            diagnostics,
            source: Some(Arc::new(source)),
        }
    }
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.diagnostics.len();
        writeln!(
            f,
            "artemis-codegenerator found {n} problem{}:",
            if n == 1 { "" } else { "s" }
        )?;
        for d in &self.diagnostics {
            writeln!(f, "{d}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for CodegenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}
