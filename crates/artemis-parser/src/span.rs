//! Source spans and 1-based line/column locations.

use std::fmt;
use std::ops::Range;

/// A half-open byte range `[start, end)` within a GraphQL source document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    /// Inclusive start byte offset.
    pub start: u32,
    /// Exclusive end byte offset.
    pub end: u32,
}

impl Span {
    /// Create a new span from byte offsets.
    #[inline]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    /// Create a span from `usize` byte offsets, saturating at `u32::MAX`.
    #[inline]
    pub fn from_usize(start: usize, end: usize) -> Self {
        Self {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            end: u32::try_from(end).unwrap_or(u32::MAX),
        }
    }

    /// Create a zero-length span at `offset`.
    #[inline]
    pub const fn empty(offset: u32) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    /// Merge two spans into the smallest span covering both.
    #[inline]
    pub const fn merge(self, other: Self) -> Self {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }

    /// Return the start byte offset as `usize`.
    #[inline]
    pub const fn start_usize(self) -> usize {
        self.start as usize
    }

    /// Return the end byte offset as `usize`.
    #[inline]
    pub const fn end_usize(self) -> usize {
        self.end as usize
    }

    /// Return the byte length of this span.
    #[inline]
    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start) as usize
    }

    /// Return `true` if this span covers zero bytes.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    /// Convert this span into a `Range<usize>` suitable for slicing `&str`.
    #[inline]
    pub const fn as_range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    /// Slice `source` using this span, returning `None` if out of bounds or not
    /// on UTF-8 boundaries.
    #[inline]
    pub fn slice(self, source: &str) -> Option<&str> {
        source.get(self.as_range())
    }
}

impl From<Span> for Range<usize> {
    #[inline]
    fn from(span: Span) -> Self {
        span.as_range()
    }
}

/// A 1-based line and column location in a GraphQL source document.
///
/// Follows the GraphQL specification `SourceLocation` convention: both `line`
/// and `column` start at `1`, `\r\n` counts as a single line terminator, and
/// `column` counts Unicode scalar values (`char`s) from the start of the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Location {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number (in Unicode scalar values).
    pub column: usize,
}

impl Location {
    /// Create a new 1-based source location.
    #[inline]
    pub const fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }

    /// Compute the 1-based [`Location`] of `byte_offset` within `source`.
    ///
    /// If `byte_offset` is past the end of `source`, it is clamped to
    /// `source.len()`. If `byte_offset` lands inside a multi-byte UTF-8
    /// sequence, it backs up to the start of that character.
    pub fn from_offset(source: &str, byte_offset: usize) -> Self {
        let mut target = byte_offset.min(source.len());
        while target > 0 && !source.is_char_boundary(target) {
            target -= 1;
        }

        let bytes = source.as_bytes();
        let mut line = 1usize;
        let mut line_start = 0usize;
        let mut i = 0usize;

        while i < target {
            match bytes[i] {
                b'\n' => {
                    line += 1;
                    i += 1;
                    line_start = i;
                }
                b'\r' => {
                    line += 1;
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\n' {
                        if i < target {
                            i += 1;
                        } else {
                            // Offset pointed between `\r` and `\n`; report end of current line.
                            line -= 1;
                            break;
                        }
                    }
                    line_start = i;
                }
                _ => i += 1,
            }
        }

        let column = source[line_start..target].chars().count() + 1;
        Self { line, column }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}
