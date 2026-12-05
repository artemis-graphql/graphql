//! Writing the generated code to its file (`spec/Output.tla`).
//!
//! Two runs of a build script can write one `write_to` path at once (cargo
//! and rust-analyzer's `cargo check` share a committed file), rustc can
//! read it at any moment, and a run can be killed or fail between two
//! writes. So the file is never written in place: unchanged content is
//! left alone (no mtime churn), and new content goes to a temporary file
//! of this process next to it, which is then renamed over it. Readers see
//! the previous output or the new one, whole; a failure leaves the
//! previous output; a killed run can leave only its own temporary file.

use std::io;
use std::path::{Path, PathBuf};

/// Where a write is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Read the file and compare it with the new content.
    Compare,
    /// Write the new content to this process's temporary file.
    WriteTemp,
    /// Rename the temporary file over the file.
    Rename,
    /// Finished: `written` is false when the file already had the content.
    Done { written: bool },
    /// A write or the rename failed: the temporary file is removed and the
    /// file is untouched.
    Failed,
}

/// What a step found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Event {
    /// The file already has the new content.
    Same,
    /// It does not (or cannot be read).
    Different,
    /// The step's I/O succeeded.
    Ok,
    /// It failed.
    Err,
}

/// The transition function: the only place the step changes.
pub(crate) const fn advance(step: Step, event: Event) -> Step {
    match (step, event) {
        (Step::Compare, Event::Same) => Step::Done { written: false },
        (Step::Compare, _) => Step::WriteTemp,
        (Step::WriteTemp, Event::Ok) => Step::Rename,
        (Step::Rename, Event::Ok) => Step::Done { written: true },
        (Step::WriteTemp | Step::Rename, _) => Step::Failed,
        (done @ (Step::Done { .. } | Step::Failed), _) => done,
    }
}

/// `.{file name}.{pid}.tmp` next to `path`: one per process, so that two
/// runs never write one temporary file.
fn temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(|| "output".into(), |n| n.to_string_lossy());
    path.with_file_name(format!(".{name}.{}.tmp", std::process::id()))
}

/// Replace the content of `path` with `code` unless it already is `code`.
/// Returns whether the file was written.
pub(crate) fn write_if_changed(path: &Path, code: &str) -> io::Result<bool> {
    let temp = temp_path(path);
    let mut error = None;
    let mut step = Step::Compare;
    loop {
        let result = match step {
            Step::Compare => {
                let same = std::fs::read(path).is_ok_and(|existing| existing == code.as_bytes());
                step = advance(step, if same { Event::Same } else { Event::Different });
                continue;
            }
            Step::WriteTemp => {
                let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
                dir.map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::write(&temp, code))
            }
            Step::Rename => std::fs::rename(&temp, path),
            Step::Done { written } => return Ok(written),
            Step::Failed => {
                let _ = std::fs::remove_file(&temp);
                return Err(error.unwrap_or_else(|| io::Error::other("write failed")));
            }
        };
        step = advance(
            step,
            match result {
                Ok(()) => Event::Ok,
                Err(e) => {
                    error = Some(e);
                    Event::Err
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `spec/Output.tla`, one process: `Compare` goes to "done" when the
    /// file is whole with this content and to "open" (the temporary file)
    /// otherwise; `Open`/`Write1`/`Write2` (one `WriteTemp` here) go on to
    /// "rename" or, by `WriteFails`, "failed"; `Rename` to "done" (written)
    /// or "failed". Ended runs stay ended.
    #[test]
    fn transitions_agree_with_the_model() {
        let steps = [
            Step::Compare,
            Step::WriteTemp,
            Step::Rename,
            Step::Done { written: false },
            Step::Done { written: true },
            Step::Failed,
        ];
        let events = [Event::Same, Event::Different, Event::Ok, Event::Err];
        for step in steps {
            for event in events {
                let expected = match (step, event) {
                    (Step::Compare, Event::Same) => Step::Done { written: false },
                    (Step::Compare, _) => Step::WriteTemp,
                    (Step::WriteTemp, Event::Ok) => Step::Rename,
                    (Step::Rename, Event::Ok) => Step::Done { written: true },
                    (Step::WriteTemp | Step::Rename, _) => Step::Failed,
                    (ended, _) => ended,
                };
                assert_eq!(advance(step, event), expected, "{step:?} {event:?}");
            }
        }
    }

    #[test]
    fn a_failed_write_leaves_the_file_and_no_temporary_file() {
        let dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/output-failed-write");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The target is a directory: the rename fails after the temporary
        // file was written.
        let path = dir.join("out.rs");
        std::fs::create_dir_all(path.join("occupied")).unwrap();
        assert!(write_if_changed(&path, "code").is_err());
        assert!(path.join("occupied").is_dir());
        assert!(!temp_path(&path).exists());
    }
}
