//! SDL sources: files, directories (read like `artemis-server`'s
//! `ServerBuilder::sdl_path`) and in-memory strings.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::error::{Diagnostic, Location};

/// One SDL text, its name in diagnostics, and the file it came from.
#[derive(Debug, Clone)]
pub(crate) struct Source<'a> {
    pub(crate) name: Cow<'a, str>,
    pub(crate) text: Cow<'a, str>,
    pub(crate) path: Option<PathBuf>,
}

/// Every file and directory read, for `cargo:rerun-if-changed`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Tracked {
    pub(crate) paths: Vec<PathBuf>,
}

/// Is `path` an SDL file by extension (`.graphql`, `.graphqls`, `.gql`)?
fn is_sdl(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "graphql" | "graphqls" | "gql"))
}

/// Read `path`: a file, or every SDL file under a directory (recursively,
/// in path order — the order `artemis-server` merges them in).
pub(crate) fn read_path(
    path: &Path,
    out: &mut Vec<Source<'_>>,
    tracked: &mut Tracked,
    errors: &mut Vec<Diagnostic>,
    io_source: &mut Option<std::io::Error>,
) {
    let display = path.display().to_string();
    tracked.paths.push(path.to_path_buf());
    if path.is_dir() {
        let mut entries = match std::fs::read_dir(path) {
            Ok(rd) => rd
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect::<Vec<_>>(),
            Err(e) => {
                errors.push(Diagnostic::new(
                    Location::Source(display),
                    format!("cannot read schema directory: {e}"),
                ));
                if io_source.is_none() {
                    *io_source = Some(e);
                }
                return;
            }
        };
        entries.sort();
        for entry in entries {
            if entry.is_dir() || is_sdl(&entry) {
                read_path(&entry, out, tracked, errors, io_source);
            }
        }
        return;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => out.push(Source {
            name: Cow::Owned(display),
            text: Cow::Owned(text),
            path: Some(path.to_path_buf()),
        }),
        Err(e) => {
            errors.push(Diagnostic::new(
                Location::Source(display),
                format!("cannot read schema file: {e}"),
            ));
            if io_source.is_none() {
                *io_source = Some(e);
            }
        }
    }
}
