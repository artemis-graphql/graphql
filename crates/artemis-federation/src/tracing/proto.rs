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

const WIRE_VARINT: u32 = 0;
const WIRE_LEN: u32 = 2;

const fn tag(field_number: u32, wire_type: u32) -> u32 {
    (field_number << 3) | wire_type
}

// google.protobuf.Timestamp field tags
const TAG_TS_SECONDS: u32 = tag(1, WIRE_VARINT);
const TAG_TS_NANOS: u32 = tag(2, WIRE_VARINT);

// Trace field tags
const TAG_TRACE_END_TIME: u32 = tag(3, WIRE_LEN);
const TAG_TRACE_START_TIME: u32 = tag(4, WIRE_LEN);
const TAG_TRACE_DURATION_NS: u32 = tag(11, WIRE_VARINT);
const TAG_TRACE_ROOT: u32 = tag(14, WIRE_LEN);

// Trace.Node field tags
const TAG_NODE_RESPONSE_NAME: u32 = tag(1, WIRE_LEN);
const TAG_NODE_INDEX: u32 = tag(2, WIRE_VARINT);
const TAG_NODE_TYPE: u32 = tag(3, WIRE_LEN);
const TAG_NODE_START_TIME: u32 = tag(8, WIRE_VARINT);
const TAG_NODE_END_TIME: u32 = tag(9, WIRE_VARINT);
const TAG_NODE_ERROR: u32 = tag(11, WIRE_LEN);
const TAG_NODE_CHILD: u32 = tag(12, WIRE_LEN);
const TAG_NODE_PARENT_TYPE: u32 = tag(13, WIRE_LEN);
const TAG_NODE_ORIGINAL_FIELD_NAME: u32 = tag(14, WIRE_LEN);

// Trace.Error field tags
const TAG_ERROR_MESSAGE: u32 = tag(1, WIRE_LEN);
const TAG_ERROR_LOCATION: u32 = tag(2, WIRE_LEN);
const TAG_ERROR_TIME_NS: u32 = tag(3, WIRE_VARINT);
const TAG_ERROR_JSON: u32 = tag(4, WIRE_LEN);

// Trace.Location field tags
const TAG_LOC_LINE: u32 = tag(1, WIRE_VARINT);
const TAG_LOC_COLUMN: u32 = tag(2, WIRE_VARINT);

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
            len += varint_len_u32(TAG_TS_SECONDS) + varint_len_u64(self.seconds.cast_unsigned());
        }
        if self.nanos != 0 {
            len += varint_len_u32(TAG_TS_NANOS)
                + varint_len_u64(i64::from(self.nanos).cast_unsigned());
        }
        len
    }

    fn encode(self, buf: &mut Vec<u8>) {
        if self.seconds != 0 {
            write_varint_u32(buf, TAG_TS_SECONDS);
            write_varint_u64(buf, self.seconds.cast_unsigned());
        }
        if self.nanos != 0 {
            write_varint_u32(buf, TAG_TS_NANOS);
            write_varint_u64(buf, i64::from(self.nanos).cast_unsigned());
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
            len += varint_len_u32(TAG_LOC_LINE) + varint_len_u32(self.line);
        }
        if self.column != 0 {
            len += varint_len_u32(TAG_LOC_COLUMN) + varint_len_u32(self.column);
        }
        len
    }

    fn encode(self, buf: &mut Vec<u8>) {
        if self.line != 0 {
            write_varint_u32(buf, TAG_LOC_LINE);
            write_varint_u32(buf, self.line);
        }
        if self.column != 0 {
            write_varint_u32(buf, TAG_LOC_COLUMN);
            write_varint_u32(buf, self.column);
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

impl TraceError {
    fn encoded_len(&self) -> usize {
        let mut len = 0;
        if !self.message.is_empty() {
            len += len_delimited_size(TAG_ERROR_MESSAGE, self.message.len());
        }
        for loc in &self.locations {
            len += len_delimited_size(TAG_ERROR_LOCATION, loc.encoded_len());
        }
        if self.time_ns != 0 {
            len += varint_len_u32(TAG_ERROR_TIME_NS) + varint_len_u64(self.time_ns);
        }
        if !self.json.is_empty() {
            len += len_delimited_size(TAG_ERROR_JSON, self.json.len());
        }
        len
    }

    fn encode(&self, buf: &mut Vec<u8>) {
        if !self.message.is_empty() {
            write_string(buf, TAG_ERROR_MESSAGE, &self.message);
        }
        for loc in &self.locations {
            write_len_prefix(buf, TAG_ERROR_LOCATION, loc.encoded_len());
            loc.encode(buf);
        }
        if self.time_ns != 0 {
            write_varint_u32(buf, TAG_ERROR_TIME_NS);
            write_varint_u64(buf, self.time_ns);
        }
        if !self.json.is_empty() {
            write_string(buf, TAG_ERROR_JSON, &self.json);
        }
    }
}

/// Identity of a `Trace.Node` (`oneof id` in `reports.proto`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum NodeId {
    /// The root node has neither `response_name` nor `index` set.
    Root,
    /// Field response name (alias if aliased, else field name).
    ResponseName(String),
    /// 0-based list element index. Because `index` is inside a proto3 `oneof`,
    /// `Index(0)` MUST still be encoded on the wire.
    Index(u32),
}

/// One node stored in a flat arena for `Trace.Node`.
#[derive(Debug)]
pub(crate) struct TraceNode {
    pub(crate) id: NodeId,
    pub(crate) original_field_name: String,
    pub(crate) return_type: String,
    pub(crate) parent_type: String,
    pub(crate) start_time: u64,
    pub(crate) end_time: u64,
    pub(crate) errors: Vec<TraceError>,
    pub(crate) children: Vec<usize>,
    /// Lazily populated once `children.len() >= 16` for O(1) lookup on wide lists/objects.
    pub(crate) child_index: Option<std::collections::HashMap<NodeId, usize>>,
}

impl TraceNode {
    pub(crate) fn new(id: NodeId) -> Self {
        Self {
            id,
            original_field_name: String::new(),
            return_type: String::new(),
            parent_type: String::new(),
            start_time: 0,
            end_time: 0,
            errors: Vec::new(),
            children: Vec::new(),
            child_index: None,
        }
    }

    fn own_fields_len(&self) -> usize {
        let mut len = 0;
        match &self.id {
            NodeId::Root => {}
            // Proto3 `oneof`: always emit when set, even for empty string or 0!
            NodeId::ResponseName(name) => {
                len += len_delimited_size(TAG_NODE_RESPONSE_NAME, name.len());
            }
            NodeId::Index(idx) => {
                len += varint_len_u32(TAG_NODE_INDEX) + varint_len_u32(*idx);
            }
        }
        if !self.return_type.is_empty() {
            len += len_delimited_size(TAG_NODE_TYPE, self.return_type.len());
        }
        if self.start_time != 0 {
            len += varint_len_u32(TAG_NODE_START_TIME) + varint_len_u64(self.start_time);
        }
        if self.end_time != 0 {
            len += varint_len_u32(TAG_NODE_END_TIME) + varint_len_u64(self.end_time);
        }
        for err in &self.errors {
            len += len_delimited_size(TAG_NODE_ERROR, err.encoded_len());
        }
        if !self.parent_type.is_empty() {
            len += len_delimited_size(TAG_NODE_PARENT_TYPE, self.parent_type.len());
        }
        if !self.original_field_name.is_empty() {
            len += len_delimited_size(TAG_NODE_ORIGINAL_FIELD_NAME, self.original_field_name.len());
        }
        len
    }

    fn encode_own_fields(&self, buf: &mut Vec<u8>) {
        match &self.id {
            NodeId::Root => {}
            NodeId::ResponseName(name) => {
                write_string(buf, TAG_NODE_RESPONSE_NAME, name);
            }
            NodeId::Index(idx) => {
                write_varint_u32(buf, TAG_NODE_INDEX);
                write_varint_u32(buf, *idx);
            }
        }
        if !self.return_type.is_empty() {
            write_string(buf, TAG_NODE_TYPE, &self.return_type);
        }
        if self.start_time != 0 {
            write_varint_u32(buf, TAG_NODE_START_TIME);
            write_varint_u64(buf, self.start_time);
        }
        if self.end_time != 0 {
            write_varint_u32(buf, TAG_NODE_END_TIME);
            write_varint_u64(buf, self.end_time);
        }
        for err in &self.errors {
            write_len_prefix(buf, TAG_NODE_ERROR, err.encoded_len());
            err.encode(buf);
        }
        if !self.parent_type.is_empty() {
            write_string(buf, TAG_NODE_PARENT_TYPE, &self.parent_type);
        }
        if !self.original_field_name.is_empty() {
            write_string(buf, TAG_NODE_ORIGINAL_FIELD_NAME, &self.original_field_name);
        }
    }
}

/// Encode a complete inline `Trace` protobuf message into one exact-sized buffer.
///
/// Both size calculation and emission are iterative so arbitrarily deep trees
/// cannot overflow the call stack.
pub(crate) fn encode_trace(
    start_time: Timestamp,
    end_time: Timestamp,
    duration_ns: u64,
    nodes: &[TraceNode],
) -> Vec<u8> {
    debug_assert!(!nodes.is_empty(), "trace arena always has root node 0");

    // Pass 1: iterative post-order encoded byte length of every node.
    let mut node_lens = vec![0usize; nodes.len()];
    let mut stack: Vec<(usize, bool)> = Vec::with_capacity(nodes.len().min(64));
    stack.push((0, false));
    while let Some((idx, children_done)) = stack.pop() {
        if children_done {
            let node = &nodes[idx];
            let mut len = node.own_fields_len();
            for &child_idx in &node.children {
                len += len_delimited_size(TAG_NODE_CHILD, node_lens[child_idx]);
            }
            node_lens[idx] = len;
        } else {
            stack.push((idx, true));
            for &child_idx in nodes[idx].children.iter().rev() {
                stack.push((child_idx, false));
            }
        }
    }

    let start_len = start_time.encoded_len();
    let end_len = end_time.encoded_len();
    let root_len = node_lens[0];

    let mut total_len = len_delimited_size(TAG_TRACE_END_TIME, end_len)
        + len_delimited_size(TAG_TRACE_START_TIME, start_len)
        + len_delimited_size(TAG_TRACE_ROOT, root_len);
    if duration_ns != 0 {
        total_len += varint_len_u32(TAG_TRACE_DURATION_NS) + varint_len_u64(duration_ns);
    }

    // Pass 2: single-allocation pre-order emission.
    let mut buf = Vec::with_capacity(total_len);
    write_len_prefix(&mut buf, TAG_TRACE_END_TIME, end_len);
    end_time.encode(&mut buf);
    write_len_prefix(&mut buf, TAG_TRACE_START_TIME, start_len);
    start_time.encode(&mut buf);
    if duration_ns != 0 {
        write_varint_u32(&mut buf, TAG_TRACE_DURATION_NS);
        write_varint_u64(&mut buf, duration_ns);
    }
    write_len_prefix(&mut buf, TAG_TRACE_ROOT, root_len);

    // Emit root and its descendants iteratively in pre-order (emitting a child's
    // tag+length prefix right before emitting that child's body).
    let mut emit_stack: Vec<(usize, usize)> = Vec::with_capacity(nodes.len().min(64));
    nodes[0].encode_own_fields(&mut buf);
    emit_stack.push((0, 0));
    while let Some((idx, next_child)) = emit_stack.last_mut() {
        let children = &nodes[*idx].children;
        if *next_child < children.len() {
            let child_idx = children[*next_child];
            *next_child += 1;
            write_len_prefix(&mut buf, TAG_NODE_CHILD, node_lens[child_idx]);
            nodes[child_idx].encode_own_fields(&mut buf);
            if !nodes[child_idx].children.is_empty() {
                emit_stack.push((child_idx, 0));
            }
        } else {
            emit_stack.pop();
        }
    }

    debug_assert_eq!(buf.len(), total_len);
    buf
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
const fn len_delimited_size(field_tag: u32, payload_len: usize) -> usize {
    varint_len_u32(field_tag) + varint_len_u64(payload_len as u64) + payload_len
}

#[inline]
fn write_varint_u32(buf: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        buf.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    buf.push((v & 0x7F) as u8);
}

#[inline]
fn write_varint_u64(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(((v & 0x7F) as u8) | 0x80);
        v >>= 7;
    }
    buf.push((v & 0x7F) as u8);
}

#[inline]
fn write_len_prefix(buf: &mut Vec<u8>, field_tag: u32, len: usize) {
    write_varint_u32(buf, field_tag);
    write_varint_u64(buf, len as u64);
}

#[inline]
fn write_string(buf: &mut Vec<u8>, field_tag: u32, s: &str) {
    write_len_prefix(buf, field_tag, s.len());
    buf.extend_from_slice(s.as_bytes());
}
