//! A small indentation-aware writer for the generated source, with the
//! few layout rules the generator needs (doc comments, signatures that
//! wrap like rustfmt's at 100 columns).

use std::fmt::{self, Write as _};

/// The line width generated code wraps at (rustfmt's default).
const MAX_WIDTH: usize = 100;
const INDENT: &str = "    ";

#[derive(Debug, Default)]
pub(crate) struct Code {
    out: String,
    depth: usize,
}

impl Code {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            out: String::with_capacity(capacity),
            depth: 0,
        }
    }

    /// The text written. Every `open`/`indent` was closed.
    pub(crate) fn finish(self) -> String {
        debug_assert_eq!(self.depth, 0, "unbalanced open/close in the emitter");
        self.out
    }

    /// Append `text`, already laid out, as it is.
    pub(crate) fn verbatim(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn leave(&mut self) {
        self.depth = self
            .depth
            .checked_sub(1)
            .expect("the emitter closed a block it did not open");
    }

    /// Width available on the current line.
    fn width(&self) -> usize {
        MAX_WIDTH.saturating_sub(self.depth * INDENT.len())
    }

    fn push_indent(&mut self) {
        for _ in 0..self.depth {
            self.out.push_str(INDENT);
        }
    }

    pub(crate) fn line(&mut self, text: &str) {
        if text.is_empty() {
            self.out.push('\n');
            return;
        }
        self.push_indent();
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// Write a formatted line directly into the output buffer without an
    /// intermediate `String` allocation.
    pub(crate) fn line_fmt(&mut self, args: fmt::Arguments<'_>) {
        self.push_indent();
        let _ = self.out.write_fmt(args);
        self.out.push('\n');
    }

    /// A line ending in an opening brace; indents what follows.
    pub(crate) fn open(&mut self, text: &str) {
        self.line(text);
        self.depth += 1;
    }

    /// A formatted line ending in an opening brace; indents what follows.
    pub(crate) fn open_fmt(&mut self, args: fmt::Arguments<'_>) {
        self.line_fmt(args);
        self.depth += 1;
    }

    /// Dedent, then a closing line.
    pub(crate) fn close(&mut self, text: &str) {
        self.leave();
        self.line(text);
    }

    /// One empty line, never two in a row and never right after an
    /// opening brace.
    pub(crate) fn blank(&mut self) {
        if !(self.out.is_empty() || self.out.ends_with("\n\n") || self.out.ends_with("{\n")) {
            self.out.push('\n');
        }
    }

    /// `///` doc comment lines for `paragraphs` (separated by an empty doc
    /// line). Code fences without a language become `text` fences, so
    /// examples in schema descriptions are not compiled as doctests.
    pub(crate) fn doc<S: AsRef<str>>(&mut self, paragraphs: &[S]) {
        let mut first = true;
        for paragraph in paragraphs {
            let paragraph = paragraph.as_ref().trim_end();
            if paragraph.trim().is_empty() {
                continue;
            }
            if !first {
                self.line("///");
            }
            first = false;
            let mut in_fence = false;
            for line in paragraph.lines() {
                let line = line.trim_end();
                let trimmed = line.trim_start();
                let line = if trimmed.starts_with("```") {
                    let opening = !in_fence;
                    in_fence = !in_fence;
                    if opening && trimmed.trim_start_matches('`').trim().is_empty() {
                        "```text"
                    } else {
                        line
                    }
                } else {
                    line
                };
                if line.is_empty() {
                    self.line("///");
                } else {
                    self.push_indent();
                    self.out.push_str("/// ");
                    self.out.push_str(line);
                    self.out.push('\n');
                }
            }
            if in_fence {
                self.line("/// ```");
            }
        }
    }

    /// `head(items, ...)tail` on one line when it fits, else with one item
    /// per line (rustfmt's vertical layout for parameters and arguments).
    /// `open_tail` is appended to `tail` when the tail opens a block.
    pub(crate) fn list(&mut self, head: &str, items: &[String], tail: &str) {
        let sep_len = items.len().saturating_sub(1) * 2;
        let items_len: usize = items.iter().map(String::len).sum();
        let one_line_len = head.len() + items_len + sep_len + tail.len();
        let has_newline =
            head.contains('\n') || tail.contains('\n') || items.iter().any(|s| s.contains('\n'));
        if one_line_len <= self.width() && !has_newline {
            self.push_indent();
            self.out.push_str(head);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    self.out.push_str(", ");
                }
                self.out.push_str(item);
            }
            self.out.push_str(tail);
            self.out.push('\n');
            if tail.ends_with('{') {
                self.depth += 1;
            }
            return;
        }
        self.open(head);
        for item in items {
            self.push_indent();
            self.out.push_str(item);
            self.out.push_str(",\n");
        }
        self.leave();
        if tail.ends_with('{') {
            self.open(tail);
        } else {
            self.line(tail);
        }
    }

    /// Does `text` fit on a line at the current depth?
    pub(crate) fn fits(&self, text: &str) -> bool {
        text.len() <= self.width()
    }

    pub(crate) fn indent(&mut self) {
        self.depth += 1;
    }

    pub(crate) fn dedent(&mut self) {
        self.leave();
    }
}

/// A Rust string literal formatter for `s` (zero intermediate allocation).
pub(crate) struct Lit<'a>(pub(crate) &'a str);

impl fmt::Display for Lit<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.0, f)
    }
}

/// A Rust string literal for `s`.
pub(crate) fn lit(s: &str) -> String {
    format!("{s:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_comments_fence_code_and_separate_paragraphs() {
        let mut c = Code::default();
        c.doc(&[
            "Line one\n\n```\nlet x = 1;\n```",
            "",
            "Second ```rust\nfn f() {}",
        ]);
        assert_eq!(
            c.finish(),
            "/// Line one\n///\n/// ```text\n/// let x = 1;\n/// ```\n///\n/// Second ```rust\n/// fn f() {}\n"
        );
    }

    #[test]
    fn unterminated_fence_is_closed() {
        let mut c = Code::default();
        c.doc(&["```graphql\ntype Query"]);
        assert_eq!(c.finish(), "/// ```graphql\n/// type Query\n/// ```\n");
    }

    #[test]
    fn lists_wrap_at_the_line_width() {
        let mut c = Code::default();
        c.open("trait T {");
        c.list("fn short(", &["&self".into()], ") -> u8;");
        let long: Vec<String> = (0..6)
            .map(|i| format!("argument_{i}: SomeLongTypeName"))
            .collect();
        c.list("fn long(", &long, ") -> u8;");
        c.close("}");
        let out = c.finish();
        assert!(out.contains("    fn short(&self) -> u8;\n"), "{out}");
        assert!(
            out.contains("    fn long(\n        argument_0: SomeLongTypeName,\n"),
            "{out}"
        );
        assert!(out.contains("        argument_5: SomeLongTypeName,\n    ) -> u8;\n"));
    }
}
