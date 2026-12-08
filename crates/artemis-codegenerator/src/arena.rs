//! Contiguous string arena and compact slice ranges for the codegen plan.
//!
//! All generated Rust identifiers and type strings live in one growable
//! `String` buffer referenced by 8-byte `Copy` [`Sym`] handles instead of
//! thousands of individual heap allocations (or `CompactStr` inline UTF-8
//! re-validations on every read).

use std::ops::Range;

/// A contiguous bump buffer of UTF-8 strings.
#[derive(Debug, Default)]
pub(crate) struct StrArena {
    buf: String,
}

/// An 8-byte `Copy` handle to a `&str` inside a [`StrArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sym {
    start: u32,
    len: u32,
}

impl Sym {
    pub(crate) const EMPTY: Self = Self { start: 0, len: 0 };

    #[inline]
    pub(crate) const fn strip_prefix_bytes(self, n: u32) -> Self {
        Self {
            start: self.start + n,
            len: self.len - n,
        }
    }
}

impl StrArena {
    pub(crate) fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: String::with_capacity(bytes),
        }
    }

    /// Append `s` and return its [`Sym`].
    #[inline]
    pub(crate) fn push(&mut self, s: &str) -> Sym {
        let start = u32::try_from(self.buf.len()).expect("arena exceeds 4 GiB");
        let len = u32::try_from(s.len()).expect("string exceeds 4 GiB");
        self.buf.push_str(s);
        Sym { start, len }
    }

    /// Borrow the string for `sym` in O(1) without UTF-8 re-validation.
    #[inline]
    pub(crate) fn get(&self, sym: Sym) -> &str {
        let start = sym.start as usize;
        &self.buf[start..start + sym.len as usize]
    }
}

/// A compact 8-byte slice range into a flat `Vec` on [`crate::plan::Plan`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IdxRange {
    start: u32,
    len: u32,
}

impl IdxRange {
    #[inline]
    pub(crate) fn new(start: usize, end: usize) -> Self {
        Self {
            start: u32::try_from(start).expect("index exceeds u32::MAX"),
            len: u32::try_from(end - start).expect("slice length exceeds u32::MAX"),
        }
    }

    #[inline]
    pub(crate) const fn is_empty(self) -> bool {
        self.len == 0
    }

    #[inline]
    pub(crate) const fn len(self) -> usize {
        self.len as usize
    }

    #[inline]
    pub(crate) const fn range(self) -> Range<usize> {
        let start = self.start as usize;
        start..start + self.len as usize
    }
}
