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
    pub const fn to_range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    /// Slice `source` using this span, returning `None` if out of bounds or not
    /// on UTF-8 boundaries.
    #[inline]
    pub fn slice(self, source: &str) -> Option<&str> {
        source.get(self.to_range())
    }
}

impl From<Span> for Range<usize> {
    #[inline]
    fn from(span: Span) -> Self {
        span.to_range()
    }
}

/// A 1-based line and column location in a GraphQL source document.
///
/// Follows the GraphQL specification `SourceLocation` convention: both `line`
/// and `column` start at `1`, `\r\n` counts as a single line terminator, and
/// `column` counts Unicode scalar values (`char`s) from the start of the line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceLocation {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number (in Unicode scalar values).
    pub column: usize,
}

impl SourceLocation {
    /// Create a new 1-based source location.
    #[inline]
    pub const fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }

    /// Compute the 1-based [`SourceLocation`] of `byte_offset` within `source`.
    ///
    /// If `byte_offset` is past the end of `source`, it is clamped to
    /// `source.len()`. If `byte_offset` lands inside a multi-byte UTF-8
    /// sequence, it backs up to the start of that character.
    pub fn from_offset(source: &str, byte_offset: usize) -> Self {
        Self::from_offset_since(source, byte_offset, 1, 0).0
    }

    /// Compute the 1-based [`SourceLocation`] for the start of `span` within
    /// `source`.
    #[inline]
    pub fn from_span(source: &str, span: Span) -> Self {
        Self::from_offset(source, span.start_usize())
    }

    /// Compute the 1-based [`SourceLocation`] of `byte_offset` starting from a known
    /// line boundary `(start_line, start_line_offset)` at or before `byte_offset`,
    /// returning `(location, line_start_offset)` so subsequent errors in source
    /// order can resume without rescanning from byte 0.
    pub(crate) fn from_offset_since(
        source: &str,
        byte_offset: usize,
        start_line: usize,
        start_line_offset: usize,
    ) -> (Self, usize) {
        const LO: u64 = 0x0101_0101_0101_0101;
        const HI: u64 = 0x8080_8080_8080_8080;
        const LF_MASK: u64 = 0x0A0A_0A0A_0A0A_0A0A;
        const CR_MASK: u64 = 0x0D0D_0D0D_0D0D_0D0D;

        let mut target = byte_offset.min(source.len());
        while target > 0 && !source.is_char_boundary(target) {
            target -= 1;
        }

        let bytes = source.as_bytes();
        let (mut line, mut line_start, mut i) = if target >= start_line_offset {
            (start_line, start_line_offset, start_line_offset)
        } else {
            (1usize, 0usize, 0usize)
        };

        while i < target {
            while i + 8 <= target {
                let chunk = u64::from_ne_bytes([
                    bytes[i],
                    bytes[i + 1],
                    bytes[i + 2],
                    bytes[i + 3],
                    bytes[i + 4],
                    bytes[i + 5],
                    bytes[i + 6],
                    bytes[i + 7],
                ]);
                let x_lf = chunk ^ LF_MASK;
                let x_cr = chunk ^ CR_MASK;
                let has_lf = x_lf.wrapping_sub(LO) & !x_lf & HI;
                let has_cr = x_cr.wrapping_sub(LO) & !x_cr & HI;
                if (has_lf | has_cr) == 0 {
                    i += 8;
                } else {
                    break;
                }
            }
            if i >= target {
                break;
            }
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

        let line_slice = &source[line_start..target];
        let column = if line_slice.is_ascii() {
            line_slice.len() + 1
        } else {
            line_slice.chars().count() + 1
        };
        (Self { line, column }, line_start)
    }
}

impl fmt::Display for SourceLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}
