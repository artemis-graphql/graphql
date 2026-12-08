//! Compact inline-first owned UTF-8 string (`24` bytes, storing up to `22` bytes
//! inline without heap allocation).

use std::borrow::{Borrow, Cow};
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

/// Maximum UTF-8 byte length stored inline without heap allocation.
pub(crate) const INLINE_CAP: usize = 22;

#[derive(Clone)]
enum Repr {
    Inline { len: u8, buf: [u8; INLINE_CAP] },
    Heap(Box<str>),
}

/// An owned UTF-8 string stored inline for strings up to 22 bytes, falling back
/// to a heap-allocated `Box<str>` for longer strings.
///
/// `CompactStr` is the same size as `String` (24 bytes on 64-bit targets) and
/// implements `Deref<Target = str>`, `AsRef<str>`, `Borrow<str>`, `Display`,
/// `PartialEq<&str>`, and `From<&str>` / `From<String>`, eliminating heap
/// allocations for GraphQL identifiers, numeric literals, and short string
/// literals.
#[derive(Clone)]
pub struct CompactStr(Repr);

const _: () = assert!(std::mem::size_of::<CompactStr>() == std::mem::size_of::<String>());

impl CompactStr {
    /// Create an empty [`CompactStr`] with zero heap allocation.
    #[inline]
    pub const fn empty() -> Self {
        Self(Repr::Inline {
            len: 0,
            buf: [0u8; INLINE_CAP],
        })
    }

    /// Create a [`CompactStr`] from a `&str`, storing strings up to 22 bytes
    /// inline without heap allocation.
    #[inline]
    pub fn new(s: &str) -> Self {
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len <= INLINE_CAP {
            #[allow(clippy::cast_possible_truncation)]
            let mut out = Self(Repr::Inline {
                len: len as u8,
                buf: [0u8; INLINE_CAP],
            });
            if let Repr::Inline { buf, .. } = &mut out.0 {
                copy_short(buf, bytes);
            }
            out
        } else {
            Self::new_heap(s)
        }
    }

    /// Internal fast constructor for validated UTF-8 lexer tokens (`Name`, `Int`,
    /// `Float`, unescaped short strings) that avoids `&str` UTF-8 char-boundary
    /// checks and length-dependent branching on the inline fast path (`len <= 22`).
    ///
    /// When at least `INLINE_CAP` bytes remain in `source` from `start`, this
    /// copies a fixed 22-byte window directly into the inline buffer with zero
    /// length branches and zero pre-zeroing; bytes at `len..INLINE_CAP` are never
    /// observed because every accessor slices `&buf[..len]`.
    #[inline]
    pub(crate) fn from_ascii_source(source: &str, start: usize, end: usize) -> Self {
        let len = end - start;
        if len <= INLINE_CAP {
            let bytes = source.as_bytes();
            if let Some(window) = bytes.get(start..start + INLINE_CAP) {
                let mut buf = [0u8; INLINE_CAP];
                buf.copy_from_slice(window);
                #[allow(clippy::cast_possible_truncation)]
                return Self(Repr::Inline {
                    len: len as u8,
                    buf,
                });
            }
            Self::from_source_tail(bytes, start, end)
        } else {
            Self::new_heap_slice(source, start, end)
        }
    }

    #[cold]
    #[inline(never)]
    fn from_source_tail(bytes: &[u8], start: usize, end: usize) -> Self {
        let src = &bytes[start..end];
        #[allow(clippy::cast_possible_truncation)]
        let mut out = Self(Repr::Inline {
            len: src.len() as u8,
            buf: [0u8; INLINE_CAP],
        });
        if let Repr::Inline { buf, .. } = &mut out.0 {
            copy_short(buf, src);
        }
        out
    }

    #[cold]
    #[inline(never)]
    fn new_heap(s: &str) -> Self {
        Self(Repr::Heap(Box::<str>::from(s)))
    }

    #[cold]
    #[inline(never)]
    fn new_heap_slice(source: &str, start: usize, end: usize) -> Self {
        Self(Repr::Heap(Box::<str>::from(&source[start..end])))
    }

    /// Return the string contents as a `&str`.
    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            Repr::Inline { len, buf } => {
                // Invariant: constructors only store valid UTF-8 bytes in `buf[..*len]`.
                std::str::from_utf8(&buf[..usize::from(*len)]).unwrap_or("")
            }
            Repr::Heap(s) => s,
        }
    }

    /// Return the underlying UTF-8 bytes without re-validating UTF-8.
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline { len, buf } => &buf[..usize::from(*len)],
            Repr::Heap(s) => s.as_bytes(),
        }
    }

    /// Return the inline backing buffer and byte length if stored inline,
    /// enabling fixed-size branchless copies into staging buffers.
    #[inline]
    pub(crate) fn as_inline(&self) -> Option<(usize, &[u8; INLINE_CAP])> {
        match &self.0 {
            Repr::Inline { len, buf } => Some((usize::from(*len), buf)),
            Repr::Heap(_) => None,
        }
    }

    /// Return the byte length of this string.
    #[inline]
    pub fn len(&self) -> usize {
        match &self.0 {
            Repr::Inline { len, .. } => usize::from(*len),
            Repr::Heap(s) => s.len(),
        }
    }

    /// Return `true` if this string has length zero.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Copy `src` (guaranteed `src.len() <= INLINE_CAP`) into `dst` using fixed-size
/// overlapping power-of-two copies so LLVM emits 2–6 inline register loads/stores
/// instead of calling libc `memcpy`.
#[inline]
fn copy_short(dst: &mut [u8; INLINE_CAP], src: &[u8]) {
    let len = src.len();
    if len >= 8 {
        dst[0..8].copy_from_slice(&src[0..8]);
        if len > 16 {
            dst[8..16].copy_from_slice(&src[8..16]);
        }
        dst[len - 8..len].copy_from_slice(&src[len - 8..len]);
    } else if len >= 4 {
        dst[0..4].copy_from_slice(&src[0..4]);
        dst[len - 4..len].copy_from_slice(&src[len - 4..len]);
    } else if len > 0 {
        dst[0] = src[0];
        if len > 1 {
            dst[1] = src[1];
            if len > 2 {
                dst[2] = src[2];
            }
        }
    }
}

impl Default for CompactStr {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Deref for CompactStr {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for CompactStr {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for CompactStr {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Borrow<str> for CompactStr {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for CompactStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for CompactStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for CompactStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for CompactStr {}

impl PartialEq<str> for CompactStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for CompactStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<String> for CompactStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<CompactStr> for str {
    #[inline]
    fn eq(&self, other: &CompactStr) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<CompactStr> for &str {
    #[inline]
    fn eq(&self, other: &CompactStr) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<CompactStr> for String {
    #[inline]
    fn eq(&self, other: &CompactStr) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialOrd for CompactStr {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CompactStr {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl Hash for CompactStr {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl From<&str> for CompactStr {
    #[inline]
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for CompactStr {
    #[inline]
    fn from(s: String) -> Self {
        if s.len() <= INLINE_CAP {
            Self::new(&s)
        } else {
            Self(Repr::Heap(s.into_boxed_str()))
        }
    }
}

impl From<Box<str>> for CompactStr {
    #[inline]
    fn from(s: Box<str>) -> Self {
        if s.len() <= INLINE_CAP {
            Self::new(&s)
        } else {
            Self(Repr::Heap(s))
        }
    }
}

impl From<Cow<'_, str>> for CompactStr {
    #[inline]
    fn from(s: Cow<'_, str>) -> Self {
        match s {
            Cow::Borrowed(b) => Self::new(b),
            Cow::Owned(o) => Self::from(o),
        }
    }
}

impl From<CompactStr> for String {
    #[inline]
    fn from(s: CompactStr) -> Self {
        match s.0 {
            Repr::Inline { len, buf } => std::str::from_utf8(&buf[..usize::from(len)])
                .unwrap_or("")
                .to_owned(),
            Repr::Heap(b) => b.into_string(),
        }
    }
}
