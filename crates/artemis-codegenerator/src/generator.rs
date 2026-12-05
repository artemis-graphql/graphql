//! The build-script API: [`Generator`].

use std::path::{Component, Path, PathBuf};

use crate::config::Config;
use crate::emit::{Frame, emit};
use crate::error::{CodegenError, Diagnostic, Location};
use crate::model::Model;
use crate::plan::{SdlEmbed, plan};
use crate::source::{Source, Tracked, read_path};

/// The default file name in `OUT_DIR`.
///
/// ```
/// assert_eq!(artemis_codegenerator::DEFAULT_OUT_FILE, "artemis_schema.rs");
/// ```
pub const DEFAULT_OUT_FILE: &str = "artemis_schema.rs";

/// The default name of the module the generated code is wrapped in when
/// it is written to `OUT_DIR`.
///
/// ```
/// use artemis_codegenerator::{DEFAULT_MODULE, Generator};
///
/// let code = Generator::new().schema_str("s.graphql", "type Query { a: Int }").render()?;
/// assert!(code.contains(&format!("pub mod {DEFAULT_MODULE} {{")));
/// # Ok::<(), artemis_codegenerator::CodegenError>(())
/// ```
pub const DEFAULT_MODULE: &str = "schema";

#[derive(Debug, Clone)]
enum Input {
    Path(PathBuf),
    Text { name: String, text: String },
}

/// Generates Rust code from SDL in a build script.
///
/// Add schema files, directories or strings, configure the mapping with a
/// [`Config`], and call [`generate`](Generator::generate). By default the
/// code goes to `$OUT_DIR/artemis_schema.rs`, wrapped in `pub mod schema`,
/// for `include!`:
///
/// ```no_run
/// // build.rs
/// use artemis_codegenerator::{CodegenError, Config, Generator, ScalarType};
///
/// fn main() -> Result<(), CodegenError> {
///     Generator::new()
///         .schema("schema") // every .graphql/.graphqls/.gql file below it
///         .config(Config::new().scalar("DateTime", ScalarType::new("crate::DateTime")))
///         .generate()?;
///     Ok(())
/// }
/// ```
///
/// ```text
/// // src/lib.rs
/// include!(concat!(env!("OUT_DIR"), "/artemis_schema.rs"));
/// // now `schema::Product`, `schema::QueryResolvers`, `schema::register`, ...
/// ```
///
/// To commit the generated code instead, write it to a module file in the
/// crate with [`write_to`](Generator::write_to); it is rewritten only when
/// its content changes. Declare it with `#[rustfmt::skip]`, so `cargo fmt`
/// leaves it as generated (the emitter's layout is close to, but not
/// exactly, rustfmt's, and a reformatted file would be rewritten by the
/// next build):
///
/// ```text
/// // src/lib.rs
/// #[rustfmt::skip]
/// mod schema;
/// ```
///
/// `generate` prints `cargo:rerun-if-changed` for every schema file and
/// directory it read — including directories, so adding a new SDL file to
/// one re-runs the build script (something a proc macro cannot track on
/// stable Rust) — even when generation fails, so fixing the schema
/// re-runs it.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct Generator {
    inputs: Vec<Input>,
    config: Config,
    out_file: Option<String>,
    write_to: Option<PathBuf>,
    module: ModuleChoice,
}

/// Whether the output is wrapped in a module.
#[derive(Debug, Clone, Default)]
enum ModuleChoice {
    /// `schema` for `OUT_DIR`, none for `write_to`.
    #[default]
    Default,
    Named(String),
    File,
}

/// What [`Generator::generate`] wrote.
///
/// ```no_run
/// // build.rs
/// use artemis_codegenerator::Generator;
///
/// let generated = Generator::new().schema("schema").write_to("src/schema.rs").generate()?;
/// if generated.written {
///     println!("cargo:warning=regenerated {}", generated.path.display());
/// }
/// # Ok::<(), artemis_codegenerator::CodegenError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generated {
    /// The file written (or left unchanged).
    pub path: PathBuf,
    /// The generated source.
    pub code: String,
    /// `false` when the file already had this content and was not
    /// rewritten.
    pub written: bool,
    /// Every schema file and directory read, in the order read: what
    /// `generate` printed `cargo:rerun-if-changed` for.
    pub tracked: Vec<PathBuf>,
}

impl Generator {
    /// A generator with no schema and the default [`Config`].
    ///
    /// ```
    /// let generator = artemis_codegenerator::Generator::new();
    /// assert!(generator.render().is_err()); // no schema yet
    /// ```
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an SDL file, or every `.graphql` / `.graphqls` / `.gql` file
    /// under a directory (recursively, in path order), merged like
    /// `artemis-server`'s `ServerBuilder::sdl_file`. Relative paths are
    /// relative to the current directory — the package root in a build
    /// script.
    ///
    /// ```no_run
    /// use artemis_codegenerator::Generator;
    ///
    /// let generator = Generator::new()
    ///     .schema("schema/inventory.graphql") // a file
    ///     .schema("schema/shared"); // a directory
    /// # let _ = generator;
    /// ```
    pub fn schema(mut self, path: impl AsRef<Path>) -> Self {
        self.inputs.push(Input::Path(path.as_ref().to_path_buf()));
        self
    }

    /// Add an SDL document from a string; `name` is used in diagnostics
    /// and as its name in the generated registration.
    ///
    /// ```
    /// use artemis_codegenerator::Generator;
    ///
    /// let code = Generator::new()
    ///     .schema_str("base.graphql", "type Query { a: Int }")
    ///     .schema_str("more.graphql", "extend type Query { b: Int }")
    ///     .render()?;
    /// assert!(code.contains("fn b(&self, ctx: &Ctx<'_>) -> Result<Option<i32>, Error>;"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn schema_str(mut self, name: impl Into<String>, sdl: impl Into<String>) -> Self {
        self.inputs.push(Input::Text {
            name: name.into(),
            text: sdl.into(),
        });
        self
    }

    /// Use `config`.
    ///
    /// ```
    /// use artemis_codegenerator::{Config, Generator, ScalarType};
    ///
    /// let generator = Generator::new()
    ///     .schema_str("s.graphql", "scalar Url type Query { home: Url }")
    ///     .config(Config::new().scalar("Url", ScalarType::new("String")));
    /// assert!(generator.render().is_ok());
    /// ```
    pub fn config(mut self, config: Config) -> Self {
        self.config = config;
        self
    }

    /// The file name in `OUT_DIR` (default `artemis_schema.rs`).
    ///
    /// ```no_run
    /// // build.rs: then `include!(concat!(env!("OUT_DIR"), "/inventory.rs"));`
    /// use artemis_codegenerator::Generator;
    ///
    /// Generator::new().schema("schema").out_file("inventory.rs").generate()?;
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn out_file(mut self, file_name: impl Into<String>) -> Self {
        self.out_file = Some(file_name.into());
        self
    }

    /// Write the code to `path` (relative to the package root in a build
    /// script) instead of `OUT_DIR`, as a module file (no wrapping module,
    /// unless [`module`](Generator::module) asks for one).
    ///
    /// ```no_run
    /// // build.rs: then `#[rustfmt::skip] mod schema;` in src/lib.rs
    /// use artemis_codegenerator::Generator;
    ///
    /// Generator::new().schema("schema").write_to("src/schema.rs").generate()?;
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn write_to(mut self, path: impl AsRef<Path>) -> Self {
        self.write_to = Some(path.as_ref().to_path_buf());
        self
    }

    /// Wrap the code in `pub mod <name> { .. }` (the default for `OUT_DIR`
    /// output, with name `schema`).
    ///
    /// ```
    /// use artemis_codegenerator::Generator;
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { a: Int }")
    ///     .module("inventory")
    ///     .render()?;
    /// assert!(code.contains("pub mod inventory {"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn module(mut self, name: impl Into<String>) -> Self {
        self.module = ModuleChoice::Named(name.into());
        self
    }

    /// Do not wrap the code in a module: the output is a module file with
    /// inner attributes (the default for [`write_to`](Generator::write_to)).
    ///
    /// ```
    /// use artemis_codegenerator::Generator;
    ///
    /// let code = Generator::new()
    ///     .schema_str("s.graphql", "type Query { a: Int }")
    ///     .module_file()
    ///     .render()?;
    /// assert!(code.contains("\n#![allow("));
    /// assert!(!code.contains("pub mod schema"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn module_file(mut self) -> Self {
        self.module = ModuleChoice::File;
        self
    }

    fn module_name(&self) -> Option<String> {
        match &self.module {
            ModuleChoice::Named(name) => Some(name.clone()),
            ModuleChoice::File => None,
            ModuleChoice::Default if self.write_to.is_some() => None,
            ModuleChoice::Default => Some(DEFAULT_MODULE.to_owned()),
        }
    }

    /// Generate the code without writing it (for tests, or to inspect).
    ///
    /// ```
    /// use artemis_codegenerator::Generator;
    ///
    /// let code = Generator::new().schema_str("s.graphql", "type Query { a: Int }").render()?;
    /// assert!(code.starts_with("// @generated by artemis-codegenerator"));
    /// # Ok::<(), artemis_codegenerator::CodegenError>(())
    /// ```
    pub fn render(&self) -> Result<String, CodegenError> {
        self.run().1
    }

    /// Generate the code and write it (to `$OUT_DIR`, or the
    /// [`write_to`](Generator::write_to) path), printing
    /// `cargo:rerun-if-changed` lines when run by Cargo.
    ///
    /// ```no_run
    /// // build.rs
    /// use artemis_codegenerator::{CodegenError, Generator};
    ///
    /// fn main() -> Result<(), CodegenError> {
    ///     Generator::new().schema("schema").generate()?;
    ///     Ok(())
    /// }
    /// ```
    pub fn generate(&self) -> Result<Generated, CodegenError> {
        let in_build_script = std::env::var_os("OUT_DIR").is_some();
        let (tracked, code) = self.run();
        if in_build_script {
            for path in &tracked.paths {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
        let code = code?;
        let path = if let Some(path) = &self.write_to {
            path.clone()
        } else {
            let Some(dir) = std::env::var_os("OUT_DIR") else {
                return Err(CodegenError::new(vec![
                    Diagnostic::new(Location::Output("OUT_DIR".into()), "OUT_DIR is not set").help(
                        "call `generate` from a build script, or write to a path with `Generator::write_to`",
                    ),
                ]));
            };
            PathBuf::from(dir).join(self.out_file.as_deref().unwrap_or(DEFAULT_OUT_FILE))
        };
        let unchanged = std::fs::read_to_string(&path).is_ok_and(|existing| existing == code);
        if !unchanged {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent).map_err(|e| write_error(&path, &e))?;
            }
            std::fs::write(&path, &code).map_err(|e| write_error(&path, &e))?;
        }
        Ok(Generated {
            path,
            code,
            written: !unchanged,
            tracked: tracked.paths,
        })
    }

    fn run(&self) -> (Tracked, Result<String, CodegenError>) {
        let mut sources = Vec::new();
        let mut tracked = Tracked::default();
        let mut diags = Vec::new();
        for input in &self.inputs {
            match input {
                Input::Path(path) => read_path(path, &mut sources, &mut tracked, &mut diags),
                Input::Text { name, text } => sources.push(Source {
                    name: name.clone(),
                    text: text.clone(),
                    path: None,
                }),
            }
        }
        if sources.is_empty() && diags.is_empty() {
            diags.push(Diagnostic::config("no schema was added").help(
                "add SDL with `Generator::schema(path)` or `Generator::schema_str(name, sdl)`",
            ));
        }
        if !diags.is_empty() {
            return (tracked, Err(CodegenError::new(diags)));
        }
        let (model, mut diags) = Model::build(&sources);
        if !diags.is_empty() {
            sort_by_source(&mut diags, &sources);
            return (tracked, Err(CodegenError::new(diags)));
        }
        let sdl = if self.config.embed_sdl {
            sources.iter().map(|s| self.embed(s)).collect()
        } else {
            Vec::new()
        };
        let plan = match plan(&model, &sources, &self.config, sdl) {
            Ok(plan) => plan,
            Err(mut diags) => {
                sort_by_source(&mut diags, &sources);
                return (tracked, Err(CodegenError::new(diags)));
            }
        };
        let frame = Frame {
            module: self.module_name(),
            sources: sources.iter().map(|s| s.name.clone()).collect(),
        };
        (tracked, Ok(emit(&plan, &frame)))
    }

    /// How the registration embeds `source`: a file with `include_str!` (by
    /// absolute path for `OUT_DIR`, by path relative to the output file for
    /// committed code), a string as a literal.
    fn embed(&self, source: &Source) -> SdlEmbed {
        let Some(path) = &source.path else {
            return SdlEmbed::Text {
                name: source.name.clone(),
                text: source.text.clone(),
            };
        };
        let absolute = absolute(path);
        let include = match &self.write_to {
            Some(out) => {
                let dir = absolute_dir(out);
                relative(&dir, &absolute).unwrap_or(absolute)
            }
            None => absolute,
        };
        SdlEmbed::File {
            name: source.name.clone(),
            include: include.to_string_lossy().replace('\\', "/"),
        }
    }
}

/// Order diagnostics as the sources were added, then by line and column;
/// configuration problems (no position) keep their order, after those.
fn sort_by_source(diags: &mut [Diagnostic], sources: &[Source]) {
    diags.sort_by_key(|d| match &d.location {
        Location::Sdl {
            source,
            line,
            column,
        } => (
            sources
                .iter()
                .position(|s| &s.name == source)
                .unwrap_or(usize::MAX),
            *line,
            *column,
        ),
        _ => (usize::MAX, usize::MAX, usize::MAX),
    });
}

fn write_error(path: &Path, e: &std::io::Error) -> CodegenError {
    CodegenError::new(vec![Diagnostic::new(
        Location::Output(path.display().to_string()),
        format!("cannot write the generated code: {e}"),
    )])
}

fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |d| d.join(path))
    };
    normalize(&joined)
}

fn absolute_dir(file: &Path) -> PathBuf {
    let abs = absolute(file);
    abs.parent().map_or(abs.clone(), Path::to_path_buf)
}

/// Remove `.` and resolve `..` lexically.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// `target` relative to directory `base` (both absolute and normalized).
fn relative(base: &Path, target: &Path) -> Option<PathBuf> {
    let base: Vec<_> = base.components().collect();
    let target: Vec<_> = target.components().collect();
    if base.first() != target.first() {
        return None;
    }
    let common = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..base.len() {
        out.push("..");
    }
    for c in &target[common..] {
        out.push(c);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative(Path::new("/a/b/src"), Path::new("/a/b/schema/x.graphql")),
            Some(PathBuf::from("../schema/x.graphql"))
        );
        assert_eq!(
            relative(Path::new("/a"), Path::new("/a/x.graphql")),
            Some(PathBuf::from("x.graphql"))
        );
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
    }

    #[test]
    fn module_defaults() {
        assert_eq!(Generator::new().module_name().as_deref(), Some("schema"));
        assert_eq!(
            Generator::new().write_to("src/schema.rs").module_name(),
            None
        );
        assert_eq!(
            Generator::new()
                .write_to("x.rs")
                .module("gen")
                .module_name()
                .as_deref(),
            Some("gen")
        );
        assert_eq!(Generator::new().module_file().module_name(), None);
    }

    #[test]
    fn no_schema_is_an_error() {
        let err = Generator::new().render().unwrap_err();
        assert_eq!(err.diagnostics[0].message, "no schema was added");
    }
}
