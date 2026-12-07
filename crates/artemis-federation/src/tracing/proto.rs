//! Hand-written proto3 wire encoder for Apollo's `Trace` message (`ftv1`).
//!
//! Field numbers and wire types follow `reports.proto` from:
//! - `apollographql/apollo-server` (`packages/usage-reporting-protobuf/src/reports.proto`,
//!   commit `f620f5ea708be8a530fe3fcfaf8348618cdd9654`, fetched 2026-12-06)
//! - `apollographql/federation-jvm` (`graphql-java-support/src/main/proto/reports.proto`,
//!   commit `0eaaf338a0076e09293dd2450e4aec28b4ee09fe`, fetched 2026-12-06)
//! - `protocolbuffers/protobuf` (`src/google/protobuf/timestamp.proto`,
//!   fetched 2026-12-06)
//!
//! Only the inline-trace subset of `Trace` (`start_time`, `end_time`,
//! `duration_ns`, `root`, plus `Node`, `Error`, `Location`, and
//! `google.protobuf.Timestamp`) is encoded.

use std::time::{SystemTime, UNIX_EPOCH};

use artemis_core::TypeRef;

const WIRE_VARINT: u8 = 0;
const WIRE_LEN: u8 = 2;

const fn tag(field_number: u8, wire_type: u8) -> u8 {
    // All inline-trace field numbers are <= 14, so `(field_number << 3) | wire_type`
    // fits in a single-byte varint (< 128).
    debug_assert!(field_number <= 15);
    (field_number << 3) | wire_type
}

// google.protobuf.Timestamp field tags
const TAG_TS_SECONDS: u8 = tag(1, WIRE_VARINT);
const TAG_TS_NANOS: u8 = tag(2, WIRE_VARINT);

// Trace field tags
const TAG_TRACE_END_TIME: u8 = tag(3, WIRE_LEN);
const TAG_TRACE_START_TIME: u8 = tag(4, WIRE_LEN);
const TAG_TRACE_DURATION_NS: u8 = tag(11, WIRE_VARINT);
const TAG_TRACE_ROOT: u8 = tag(14, WIRE_LEN);

// Trace.Node field tags
const TAG_NODE_RESPONSE_NAME: u8 = tag(1, WIRE_LEN);
const TAG_NODE_INDEX: u8 = tag(2, WIRE_VARINT);
const TAG_NODE_TYPE: u8 = tag(3, WIRE_LEN);
const TAG_NODE_START_TIME: u8 = tag(8, WIRE_VARINT);
const TAG_NODE_END_TIME: u8 = tag(9, WIRE_VARINT);
const TAG_NODE_ERROR: u8 = tag(11, WIRE_LEN);
const TAG_NODE_CHILD: u8 = tag(12, WIRE_LEN);
const TAG_NODE_PARENT_TYPE: u8 = tag(13, WIRE_LEN);
const TAG_NODE_ORIGINAL_FIELD_NAME: u8 = tag(14, WIRE_LEN);

// Trace.Error field tags
const TAG_ERROR_MESSAGE: u8 = tag(1, WIRE_LEN);
const TAG_ERROR_LOCATION: u8 = tag(2, WIRE_LEN);
const TAG_ERROR_TIME_NS: u8 = tag(3, WIRE_VARINT);
const TAG_ERROR_JSON: u8 = tag(4, WIRE_LEN);

// Trace.Location field tags
const TAG_LOC_LINE: u8 = tag(1, WIRE_VARINT);
const TAG_LOC_COLUMN: u8 = tag(2, WIRE_VARINT);

/// Sentinel index for empty intrusive links in the node/error arenas.
pub(crate) const NONE: u32 = u32::MAX;

/// Byte slice inside [`StringTable`]. `len == 0` represents the empty string
/// (and is also used as the empty-bucket sentinel inside the interner table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct StrSpan {
    pub(crate) offset: u32,
    pub(crate) len: u32,
}

impl StrSpan {
    pub(crate) const EMPTY: Self = Self { offset: 0, len: 0 };

    #[inline]
    pub(crate) const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Request-local string arena and open-addressed interner for `ftv1` field,
/// parent type, and return type names.
///
/// A typical GraphQL query resolves hundreds or thousands of fields that share
/// only a handful of distinct schema strings, so interning collapses per-field
/// string allocations down to O(unique strings) in one contiguous buffer.
#[derive(Debug)]
pub(crate) struct StringTable {
    buf: String,
    buckets: Vec<StrSpan>,
    count: usize,
}

impl StringTable {
    pub(crate) fn new() -> Self {
        Self {
            buf: String::with_capacity(256),
            buckets: vec![StrSpan::EMPTY; 64],
            count: 0,
        }
    }

    #[inline]
    pub(crate) fn get(&self, span: StrSpan) -> &str {
        if span.len == 0 {
            return "";
        }
        let start = span.offset as usize;
        let end = start + span.len as usize;
        &self.buf[start..end]
    }

    /// Intern `s` and return its [`StrSpan`].
    #[inline]
    pub(crate) fn intern(&mut self, s: &str) -> StrSpan {
        if s.is_empty() {
            return StrSpan::EMPTY;
        }
        let hash = fnv1a_hash(s.as_bytes());
        let mask = self.buckets.len() - 1;
        let mut slot = hash & mask;
        loop {
            let entry = self.buckets[slot];
            if entry.len == 0 {
                break;
            }
            if entry.len as usize == s.len() && self.get(entry) == s {
                return entry;
            }
            slot = (slot + 1) & mask;
        }
        let offset = u32::try_from(self.buf.len()).expect("ftv1 string table overflow");
        let len = u32::try_from(s.len()).expect("ftv1 string length overflow");
        self.buf.push_str(s);
        let span = StrSpan { offset, len };
        self.insert_new(slot, span);
        span
    }

    /// Format `ty` directly into the arena (without `core::fmt` or temporary
    /// `String` allocation) and intern the resulting GraphQL type string.
    #[inline]
    pub(crate) fn intern_type_ref(&mut self, ty: &TypeRef) -> StrSpan {
        if let TypeRef::Named(name) = ty {
            return self.intern(name);
        }
        let start = self.buf.len();
        write_type_ref(&mut self.buf, ty);
        let written_len = self.buf.len() - start;
        let hash = fnv1a_hash(&self.buf.as_bytes()[start..]);
        let mask = self.buckets.len() - 1;
        let mut slot = hash & mask;
        loop {
            let entry = self.buckets[slot];
            if entry.len == 0 {
                break;
            }
            if entry.len as usize == written_len {
                let e_start = entry.offset as usize;
                let e_end = e_start + entry.len as usize;
                if self.buf.as_bytes()[e_start..e_end] == self.buf.as_bytes()[start..] {
                    self.buf.truncate(start);
                    return entry;
                }
            }
            slot = (slot + 1) & mask;
        }
        let offset = u32::try_from(start).expect("ftv1 string table overflow");
        let len = u32::try_from(written_len).expect("ftv1 string length overflow");
        let span = StrSpan { offset, len };
        self.insert_new(slot, span);
        span
    }

    fn insert_new(&mut self, slot: usize, span: StrSpan) {
        self.buckets[slot] = span;
        self.count += 1;
        if self.count * 2 >= self.buckets.len() {
            self.grow_buckets();
        }
    }

    #[cold]
    fn grow_buckets(&mut self) {
        let new_cap = self.buckets.len() * 2;
        let mask = new_cap - 1;
        let mut new_buckets = vec![StrSpan::EMPTY; new_cap];
        for &entry in &self.buckets {
            if entry.len == 0 {
                continue;
            }
            let start = entry.offset as usize;
            let end = start + entry.len as usize;
            let hash = fnv1a_hash(&self.buf.as_bytes()[start..end]);
            let mut slot = hash & mask;
            while new_buckets[slot].len != 0 {
                slot = (slot + 1) & mask;
            }
            new_buckets[slot] = entry;
        }
        self.buckets = new_buckets;
    }
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn fnv1a_hash(bytes: &[u8]) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h as usize
}

fn write_type_ref(buf: &mut String, ty: &TypeRef) {
    match ty {
        TypeRef::Named(name) => buf.push_str(name),
        TypeRef::List(inner) => {
            buf.push('[');
            write_type_ref(buf, inner);
            buf.push(']');
        }
        TypeRef::NonNull(inner) => {
            write_type_ref(buf, inner);
            buf.push('!');
        }
    }
}

/// `google.protobuf.Timestamp`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Timestamp {
    pub(crate) seconds: i64,
    pub(crate) nanos: i32,
}

impl Timestamp {
    pub(crate) fn from_system_time(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(dur) => Self {
                seconds: i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
                nanos: i32::try_from(dur.subsec_nanos()).unwrap_or(0),
            },
            Err(err) => {
                // `google.protobuf.Timestamp` represents negative instants with
                // negative `seconds` and non-negative `nanos` counting forward.
                let dur = err.duration();
                let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
                let sub = i32::try_from(dur.subsec_nanos()).unwrap_or(0);
                if sub == 0 {
                    Self {
                        seconds: -secs,
                        nanos: 0,
                    }
                } else {
                    Self {
                        seconds: -secs - 1,
                        nanos: 1_000_000_000 - sub,
                    }
                }
            }
        }
    }

    fn encoded_len(self) -> usize {
        let mut len = 0;
        if self.seconds != 0 {
            len += 1 + varint_len_u64(self.seconds.cast_unsigned());
        }
        if self.nanos != 0 {
            len += 1 + varint_len_u64(i64::from(self.nanos).cast_unsigned());
        }
        len
    }

    fn encode(self, w: &mut ProtoWriter<'_>) {
        if self.seconds != 0 {
            w.write_byte(TAG_TS_SECONDS);
            w.write_varint_u64(self.seconds.cast_unsigned());
        }
        if self.nanos != 0 {
            w.write_byte(TAG_TS_NANOS);
            w.write_varint_u64(i64::from(self.nanos).cast_unsigned());
        }
    }
}

/// `Trace.Location`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TraceLocation {
    pub(crate) line: u32,
    pub(crate) column: u32,
}

impl TraceLocation {
    fn encoded_len(self) -> usize {
        let mut len = 0;
        if self.line != 0 {
            len += 1 + varint_len_u32(self.line);
        }
        if self.column != 0 {
            len += 1 + varint_len_u32(self.column);
        }
        len
    }

    fn encode(self, w: &mut ProtoWriter<'_>) {
        if self.line != 0 {
            w.write_byte(TAG_LOC_LINE);
            w.write_varint_u32(self.line);
        }
        if self.column != 0 {
            w.write_byte(TAG_LOC_COLUMN);
            w.write_varint_u32(self.column);
        }
    }
}

/// `Trace.Error`.
#[derive(Debug, Clone)]
pub(crate) struct TraceError {
    pub(crate) message: String,
    pub(crate) locations: Vec<TraceLocation>,
    pub(crate) time_ns: u64,
    pub(crate) json: String,
}

/// Error entry stored in a flat arena on `TraceTree`, chained per node via
/// `next_error`.
#[derive(Debug)]
pub(crate) struct TraceErrorEntry {
    pub(crate) error: TraceError,
    pub(crate) next_error: u32,
}

impl TraceError {
    fn encoded_len(&self) -> usize {
        let mut len = 0;
        if !self.message.is_empty() {
            len += len_delimited_size(self.message.len());
        }
        for loc in &self.locations {
            len += len_delimited_size(loc.encoded_len());
        }
        if self.time_ns != 0 {
            len += 1 + varint_len_u64(self.time_ns);
        }
        if !self.json.is_empty() {
            len += len_delimited_size(self.json.len());
        }
        len
    }

    fn encode(&self, w: &mut ProtoWriter<'_>) {
        if !self.message.is_empty() {
            w.write_string(TAG_ERROR_MESSAGE, &self.message);
        }
        for loc in &self.locations {
            w.write_len_prefix(TAG_ERROR_LOCATION, loc.encoded_len());
            loc.encode(w);
        }
        if self.time_ns != 0 {
            w.write_byte(TAG_ERROR_TIME_NS);
            w.write_varint_u64(self.time_ns);
        }
        if !self.json.is_empty() {
            w.write_string(TAG_ERROR_JSON, &self.json);
        }
    }
}

/// Identity of a `Trace.Node` (`oneof id` in `reports.proto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum NodeId {
    /// The root node has neither `response_name` nor `index` set.
    Root,
    /// Field response name (alias if aliased, else field name) interned in [`StringTable`].
    ResponseName(StrSpan),
    /// 0-based list element index. Because `index` is inside a proto3 `oneof`,
    /// `Index(0)` MUST still be encoded on the wire.
    Index(u32),
}

/// One node stored in a flat arena for `Trace.Node`.
///
/// Owns no heap allocations of its own: strings live in [`StringTable`],
/// children form an intrusive singly-linked list (`first_child` / `last_child`
/// / `next_sibling`), and errors live in a separate flat arena.
#[derive(Debug)]
pub(crate) struct TraceNode {
    pub(crate) id: NodeId,
    pub(crate) original_field_name: StrSpan,
    pub(crate) return_type: StrSpan,
    pub(crate) parent_type: StrSpan,
    pub(crate) start_time: u64,
    pub(crate) end_time: u64,
    pub(crate) parent: u32,
    pub(crate) first_child: u32,
    pub(crate) last_child: u32,
    pub(crate) next_sibling: u32,
    pub(crate) child_count: u32,
    pub(crate) first_error: u32,
    pub(crate) encoded_len: u32,
    pub(crate) sequential_indices: bool,
    pub(crate) indexed: bool,
}

impl TraceNode {
    #[inline]
    pub(crate) const fn new(id: NodeId, parent: u32) -> Self {
        Self {
            id,
            original_field_name: StrSpan::EMPTY,
            return_type: StrSpan::EMPTY,
            parent_type: StrSpan::EMPTY,
            start_time: 0,
            end_time: 0,
            parent,
            first_child: NONE,
            last_child: NONE,
            next_sibling: NONE,
            child_count: 0,
            first_error: NONE,
            encoded_len: 0,
            sequential_indices: true,
            indexed: false,
        }
    }

    #[inline]
    fn own_fields_len(&self, errors: &[TraceErrorEntry]) -> usize {
        let mut len = 0;
        match self.id {
            NodeId::Root => {}
            // Proto3 `oneof`: always emit when set, even for empty string or 0!
            NodeId::ResponseName(span) => {
                len += len_delimited_size(span.len as usize);
            }
            NodeId::Index(idx) => {
                len += 1 + varint_len_u32(idx);
            }
        }
        if !self.return_type.is_empty() {
            len += len_delimited_size(self.return_type.len as usize);
        }
        if self.start_time != 0 {
            len += 1 + varint_len_u64(self.start_time);
        }
        if self.end_time != 0 {
            len += 1 + varint_len_u64(self.end_time);
        }
        let mut err_idx = self.first_error;
        while err_idx != NONE {
            let entry = &errors[err_idx as usize];
            len += len_delimited_size(entry.error.encoded_len());
            err_idx = entry.next_error;
        }
        if !self.parent_type.is_empty() {
            len += len_delimited_size(self.parent_type.len as usize);
        }
        if !self.original_field_name.is_empty() {
            len += len_delimited_size(self.original_field_name.len as usize);
        }
        len
    }

    #[inline]
    fn encode_own_fields(
        &self,
        w: &mut ProtoWriter<'_>,
        strings: &StringTable,
        errors: &[TraceErrorEntry],
    ) {
        match self.id {
            NodeId::Root => {}
            NodeId::ResponseName(span) => {
                w.write_string(TAG_NODE_RESPONSE_NAME, strings.get(span));
            }
            NodeId::Index(idx) => {
                w.write_byte(TAG_NODE_INDEX);
                w.write_varint_u32(idx);
            }
        }
        if !self.return_type.is_empty() {
            w.write_string(TAG_NODE_TYPE, strings.get(self.return_type));
        }
        if self.start_time != 0 {
            w.write_byte(TAG_NODE_START_TIME);
            w.write_varint_u64(self.start_time);
        }
        if self.end_time != 0 {
            w.write_byte(TAG_NODE_END_TIME);
            w.write_varint_u64(self.end_time);
        }
        let mut err_idx = self.first_error;
        while err_idx != NONE {
            let entry = &errors[err_idx as usize];
            w.write_len_prefix(TAG_NODE_ERROR, entry.error.encoded_len());
            entry.error.encode(w);
            err_idx = entry.next_error;
        }
        if !self.parent_type.is_empty() {
            w.write_string(TAG_NODE_PARENT_TYPE, strings.get(self.parent_type));
        }
        if !self.original_field_name.is_empty() {
            w.write_string(
                TAG_NODE_ORIGINAL_FIELD_NAME,
                strings.get(self.original_field_name),
            );
        }
    }
}

/// Encode a complete inline `Trace` protobuf message into the prefix of a
/// buffer sized for base64 encoding, returning `(buf, proto_len)`.
///
/// Both size calculation and emission are iterative so arbitrarily deep trees
/// cannot overflow the call stack. Because every child node is allocated after
/// its parent (`child_idx > parent_idx`), Pass 1 computes every node's encoded
/// length in a single reverse linear scan with zero scratch allocations.
pub(crate) fn encode_trace(
    start_time: Timestamp,
    end_time: Timestamp,
    duration_ns: u64,
    nodes: &mut [TraceNode],
    strings: &StringTable,
    errors: &[TraceErrorEntry],
) -> (Vec<u8>, usize) {
    debug_assert!(!nodes.is_empty(), "trace arena always has root node 0");

    // Pass 1: bottom-up encoded byte length in reverse arena order (every child
    // has a strictly greater index than its parent).
    for idx in (0..nodes.len()).rev() {
        let mut len = nodes[idx].own_fields_len(errors);
        let mut child = nodes[idx].first_child;
        while child != NONE {
            debug_assert!(
                (child as usize) > idx,
                "child arena index must exceed parent"
            );
            let child_node = &nodes[child as usize];
            len += len_delimited_size(child_node.encoded_len as usize);
            child = child_node.next_sibling;
        }
        nodes[idx].encoded_len = u32::try_from(len).expect("ftv1 trace exceeds 4 GiB");
    }

    let start_len = start_time.encoded_len();
    let end_len = end_time.encoded_len();
    let root_len = nodes[0].encoded_len as usize;

    let mut total_len =
        len_delimited_size(end_len) + len_delimited_size(start_len) + len_delimited_size(root_len);
    if duration_ns != 0 {
        total_len += 1 + varint_len_u64(duration_ns);
    }

    // Pass 2: single-allocation pre-order emission into a buffer sized for the
    // final base64 string so `base64::encode_in_place` needs no second buffer.
    let mut buf = vec![0u8; super::base64::encoded_len(total_len)];
    {
        let mut w = ProtoWriter::new(&mut buf[..total_len]);
        w.write_len_prefix(TAG_TRACE_END_TIME, end_len);
        end_time.encode(&mut w);
        w.write_len_prefix(TAG_TRACE_START_TIME, start_len);
        start_time.encode(&mut w);
        if duration_ns != 0 {
            w.write_byte(TAG_TRACE_DURATION_NS);
            w.write_varint_u64(duration_ns);
        }
        w.write_len_prefix(TAG_TRACE_ROOT, root_len);

        nodes[0].encode_own_fields(&mut w, strings, errors);
        let mut inline_stack = [0u32; 64];
        let mut inline_len = 0usize;
        let mut overflow_stack: Vec<u32> = Vec::new();

        let mut next = nodes[0].first_child;
        while next != NONE {
            let node = &nodes[next as usize];
            let sibling = node.next_sibling;
            let first_child = node.first_child;

            w.write_len_prefix(TAG_NODE_CHILD, node.encoded_len as usize);
            node.encode_own_fields(&mut w, strings, errors);

            if first_child != NONE {
                if sibling != NONE {
                    if inline_len < inline_stack.len() {
                        inline_stack[inline_len] = sibling;
                        inline_len += 1;
                    } else {
                        overflow_stack.push(sibling);
                    }
                }
                next = first_child;
            } else if sibling != NONE {
                next = sibling;
            } else if let Some(popped) = overflow_stack.pop() {
                next = popped;
            } else if inline_len > 0 {
                inline_len -= 1;
                next = inline_stack[inline_len];
            } else {
                next = NONE;
            }
        }
        debug_assert_eq!(w.pos, total_len);
    }

    (buf, total_len)
}

struct ProtoWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> ProtoWriter<'a> {
    #[inline]
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn write_byte(&mut self, b: u8) {
        self.buf[self.pos] = b;
        self.pos += 1;
    }

    #[inline]
    fn write_varint_u32(&mut self, mut v: u32) {
        while v >= 0x80 {
            self.buf[self.pos] = ((v & 0x7F) as u8) | 0x80;
            self.pos += 1;
            v >>= 7;
        }
        self.buf[self.pos] = (v & 0x7F) as u8;
        self.pos += 1;
    }

    #[inline]
    fn write_varint_u64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf[self.pos] = ((v & 0x7F) as u8) | 0x80;
            self.pos += 1;
            v >>= 7;
        }
        self.buf[self.pos] = (v & 0x7F) as u8;
        self.pos += 1;
    }

    #[inline]
    fn write_len_prefix(&mut self, field_tag: u8, len: usize) {
        self.write_byte(field_tag);
        self.write_varint_u64(len as u64);
    }

    #[inline]
    fn write_string(&mut self, field_tag: u8, s: &str) {
        let bytes = s.as_bytes();
        self.write_len_prefix(field_tag, bytes.len());
        let end = self.pos + bytes.len();
        self.buf[self.pos..end].copy_from_slice(bytes);
        self.pos = end;
    }
}

#[inline]
const fn varint_len_u32(v: u32) -> usize {
    if v < (1 << 7) {
        1
    } else if v < (1 << 14) {
        2
    } else if v < (1 << 21) {
        3
    } else if v < (1 << 28) {
        4
    } else {
        5
    }
}

#[inline]
const fn varint_len_u64(v: u64) -> usize {
    let bits = 64 - v.leading_zeros() as usize;
    if bits == 0 { 1 } else { bits.div_ceil(7) }
}

#[inline]
const fn len_delimited_size(payload_len: usize) -> usize {
    1 + varint_len_u64(payload_len as u64) + payload_len
}
