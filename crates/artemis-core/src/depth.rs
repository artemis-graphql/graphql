//! Iterative selection-depth measurement and SCC graph solver.
//!
//! Used both by the default execution depth guard in [`crate::executor`] (which
//! enforces [`DEFAULT_MAX_DEPTH`] without requiring any [`crate::Instrumentation`]
//! to be installed) and by [`crate::MaxDepthInstrumentation`] /
//! [`crate::MaxComplexityInstrumentation`].
//!
//! Every traversal in this module is strictly iterative so arbitrary fragment
//! chains cannot overflow the native call stack.

use std::collections::HashMap;
use std::hash::BuildHasher;

use artemis_parser as ast;

/// Default maximum selection-set nesting depth enforced on every request
/// unless overridden via [`crate::ExecutionRequest::max_depth`] (or
/// `artemis_server::ServerBuilder::max_depth`).
///
/// Measured on a 2 MiB thread in debug builds, worst-case execution overflows
/// at depth 77 (nested list fields along a `@defer`/`@stream` spine) and plain
/// synchronous execution overflows at depth 129. `50` leaves comfortable
/// headroom for transport/server frames and platform frame-size differences
/// while remaining far above realistic queries and standard introspection
/// (depth 11–13).
pub const DEFAULT_MAX_DEPTH: usize = 50;

/// Stack-first LIFO stack for `Copy` elements: keeps up to `N` elements inline
/// on the stack (zero heap allocations for common depths) and spills to a `Vec`
/// only when deeper, preserving strict LIFO order without recursion.
pub(crate) struct InlineStack<T: Copy, const N: usize> {
    inline: [T; N],
    inline_len: usize,
    overflow: Vec<T>,
}

impl<T: Copy, const N: usize> InlineStack<T, N> {
    #[inline]
    pub(crate) const fn new(zero: T) -> Self {
        Self {
            inline: [zero; N],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, value: T) {
        if self.inline_len < N {
            self.inline[self.inline_len] = value;
            self.inline_len += 1;
        } else {
            self.overflow.push(value);
        }
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> Option<T> {
        if let Some(top) = self.overflow.pop() {
            Some(top)
        } else if self.inline_len > 0 {
            self.inline_len -= 1;
            Some(self.inline[self.inline_len])
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn last_mut(&mut self) -> Option<&mut T> {
        if let Some(top) = self.overflow.last_mut() {
            Some(top)
        } else if self.inline_len > 0 {
            Some(&mut self.inline[self.inline_len - 1])
        } else {
            None
        }
    }

    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.inline_len == 0
    }

    #[inline]
    pub(crate) fn contains(&self, needle: &T) -> bool
    where
        T: PartialEq,
    {
        self.inline[..self.inline_len].contains(needle) || self.overflow.contains(needle)
    }
}

/// Zero-init-overhead LIFO stack of selection slices for field collection walks:
/// avoids zeroing an inline array on the common no-fragment path and avoids heap
/// allocation for up to 2 nested inline fragments / spreads.
pub(crate) enum SliceStack<'a> {
    Empty,
    One(&'a [ast::Selection]),
    Two(&'a [ast::Selection], &'a [ast::Selection]),
    Many(Vec<&'a [ast::Selection]>),
}

impl<'a> SliceStack<'a> {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self::Empty
    }

    #[inline]
    pub(crate) fn push(&mut self, slice: &'a [ast::Selection]) {
        match self {
            Self::Empty => *self = Self::One(slice),
            Self::One(a) => *self = Self::Two(a, slice),
            Self::Two(a, b) => *self = Self::Many(vec![*a, *b, slice]),
            Self::Many(v) => v.push(slice),
        }
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> Option<&'a [ast::Selection]> {
        match self {
            Self::Empty => None,
            Self::One(a) => {
                let res = *a;
                *self = Self::Empty;
                Some(res)
            }
            Self::Two(a, b) => {
                let res = *b;
                *self = Self::One(a);
                Some(res)
            }
            Self::Many(v) => v.pop(),
        }
    }
}

/// Fibonacci hasher for `usize` AST node pointers (derived from contiguous
/// `Vec<Definition>` addresses, so golden-ratio hashing spreads keys uniformly
/// without `SipHash` or thread-local `RandomState` lookups).
#[derive(Default, Clone, Copy)]
struct BuildPtrHasher;

struct PtrHasher(u64);

impl BuildHasher for BuildPtrHasher {
    type Hasher = PtrHasher;

    #[inline]
    fn build_hasher(&self) -> PtrHasher {
        PtrHasher(0)
    }
}

impl std::hash::Hasher for PtrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.0 = ((n as u64) >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// Memoization state for a fragment during iterative DAG analysis.
#[derive(Clone, Copy)]
pub(crate) enum FragMetricState {
    Visiting,
    Done(usize),
}

/// Inline-first memo table mapping fragment definition pointer addresses to
/// [`FragMetricState`]: zero heap allocations, zero `memcmp`, and zero `SipHash`
/// for up to 24 distinct reachable fragments, spilling to a Fibonacci-hashed
/// `HashMap` beyond that.
pub(crate) struct FragMemo {
    keys: [usize; 24],
    vals: [usize; 24],
    done_bits: u32,
    inline_len: usize,
    overflow_map: Option<HashMap<usize, usize, BuildPtrHasher>>,
    overflow_states: Vec<FragMetricState>,
}

impl FragMemo {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            keys: [0; 24],
            vals: [0; 24],
            done_bits: 0,
            inline_len: 0,
            overflow_map: None,
            overflow_states: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, ptr: usize) -> Option<FragMetricState> {
        if let Some(map) = &self.overflow_map {
            map.get(&ptr).map(|&id| self.overflow_states[id])
        } else {
            for (i, &k) in self.keys[..self.inline_len].iter().enumerate() {
                if k == ptr {
                    return Some(if (self.done_bits >> i) & 1 != 0 {
                        FragMetricState::Done(self.vals[i])
                    } else {
                        FragMetricState::Visiting
                    });
                }
            }
            None
        }
    }

    #[inline]
    pub(crate) fn insert_visiting(&mut self, ptr: usize) -> usize {
        if let Some(map) = &mut self.overflow_map {
            let id = self.overflow_states.len();
            map.insert(ptr, id);
            self.overflow_states.push(FragMetricState::Visiting);
            return id;
        }
        if self.inline_len < self.keys.len() {
            let id = self.inline_len;
            self.keys[id] = ptr;
            self.inline_len += 1;
            return id;
        }
        let mut map = HashMap::with_capacity_and_hasher(self.keys.len() * 2, BuildPtrHasher);
        self.overflow_states.reserve(self.keys.len() * 2);
        for i in 0..self.keys.len() {
            map.insert(self.keys[i], i);
            let state = if (self.done_bits >> i) & 1 != 0 {
                FragMetricState::Done(self.vals[i])
            } else {
                FragMetricState::Visiting
            };
            self.overflow_states.push(state);
        }
        let id = self.overflow_states.len();
        map.insert(ptr, id);
        self.overflow_states.push(FragMetricState::Visiting);
        self.overflow_map = Some(map);
        id
    }

    #[inline]
    pub(crate) fn set_done(&mut self, id: usize, value: usize) {
        if self.overflow_map.is_some() {
            self.overflow_states[id] = FragMetricState::Done(value);
        } else {
            self.vals[id] = value;
            self.done_bits |= 1u32 << id;
        }
    }
}

/// Inline-first document fragment lookup table (first definition wins):
/// zero heap allocations for documents with `<= 24` fragment definitions.
#[allow(clippy::large_enum_variant)]
pub(crate) enum FragTable<'d> {
    Empty,
    Inline {
        entries: [(&'d str, &'d ast::FragmentDefinition); 24],
        len: usize,
    },
    Map(HashMap<&'d str, &'d ast::FragmentDefinition>),
}

impl<'d> FragTable<'d> {
    pub(crate) fn from_document(document: &'d ast::Document) -> Self {
        let mut first: Option<&'d ast::FragmentDefinition> = None;
        let mut inline: Option<([(&'d str, &'d ast::FragmentDefinition); 24], usize)> = None;
        let mut map: Option<HashMap<&'d str, &'d ast::FragmentDefinition>> = None;

        for def in &document.definitions {
            let ast::Definition::Fragment(frag) = def else {
                continue;
            };
            let name = frag.name.as_str();
            if let Some(m) = &mut map {
                m.entry(name).or_insert(frag);
            } else if let Some((entries, len)) = &mut inline {
                if entries[..*len].iter().any(|&(k, _)| k == name) {
                    continue;
                }
                if *len < entries.len() {
                    entries[*len] = (name, frag);
                    *len += 1;
                } else {
                    let mut m = HashMap::with_capacity(entries.len() * 2);
                    for &(k, f) in entries.iter() {
                        m.insert(k, f);
                    }
                    m.insert(name, frag);
                    map = Some(m);
                }
            } else if let Some(prev) = first {
                if prev.name.as_str() == name {
                    continue;
                }
                let mut entries = [(prev.name.as_str(), prev); 24];
                entries[1] = (name, frag);
                inline = Some((entries, 2));
            } else {
                first = Some(frag);
            }
        }

        if let Some(m) = map {
            Self::Map(m)
        } else if let Some((entries, len)) = inline {
            Self::Inline { entries, len }
        } else if let Some(f) = first {
            let entries = [(f.name.as_str(), f); 24];
            Self::Inline { entries, len: 1 }
        } else {
            Self::Empty
        }
    }

    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub(crate) fn get(&self, name: &str) -> Option<&'d ast::FragmentDefinition> {
        match self {
            Self::Empty => None,
            Self::Inline { entries, len } => {
                for &(k, f) in &entries[..*len] {
                    if k == name {
                        return Some(f);
                    }
                }
                None
            }
            Self::Map(m) => m.get(name).copied(),
        }
    }
}

/// Visit strongly connected components of a directed graph in reverse
/// topological order (sinks first), iteratively in O(V + E) time using flat CSR
/// storage (O(1) allocations independent of node count).
///
/// Each entry `nodes[u]` is `(payload, edges)` where each edge is
/// `(target, weight)`.
pub(crate) fn for_each_scc_reverse_topo(
    nodes: &[(usize, Vec<(usize, usize)>)],
    mut visit: impl FnMut(&[usize]),
) {
    let n = nodes.len();
    if n == 0 {
        return;
    }

    // 1. Iterative DFS finish order on the forward graph (Kosaraju pass 1).
    let mut order = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    let mut stack = InlineStack::<(usize, usize), 32>::new((0, 0));
    for start in 0..n {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        stack.push((start, 0));
        while let Some(&mut (node, ref mut next)) = stack.last_mut() {
            if let Some(&(target, _)) = nodes[node].1.get(*next) {
                *next += 1;
                if !std::mem::replace(&mut visited[target], true) {
                    stack.push((target, 0));
                }
            } else {
                order.push(node);
                stack.pop();
            }
        }
    }

    // 2. Reversed adjacency lists in flat CSR format (2 Vecs instead of N + 1).
    let mut rev_offsets = vec![0usize; n + 1];
    let mut total_edges = 0usize;
    for (_, edges) in nodes {
        total_edges += edges.len();
        for &(target, _) in edges {
            rev_offsets[target + 1] += 1;
        }
    }
    for i in 0..n {
        rev_offsets[i + 1] += rev_offsets[i];
    }
    let mut rev_edges = vec![0usize; total_edges];
    let mut write_pos = rev_offsets[..n].to_vec();
    for (from, (_, edges)) in nodes.iter().enumerate() {
        for &(target, _) in edges {
            rev_edges[write_pos[target]] = from;
            write_pos[target] += 1;
        }
    }
    drop(write_pos);

    // 3. Components on the reversed graph in reverse finish order (Kosaraju pass 2),
    // stored flat in `scc_members` + `scc_bounds`. Reuse `visited` (all `true`
    // after pass 1) as `unassigned`.
    let unassigned = &mut visited;
    let mut scc_members = Vec::with_capacity(n);
    let mut scc_bounds = Vec::with_capacity(n + 1);
    scc_bounds.push(0);
    let mut dfs = InlineStack::<usize, 32>::new(0);
    for &start in order.iter().rev() {
        if !unassigned[start] {
            continue;
        }
        unassigned[start] = false;
        dfs.push(start);
        while let Some(u) = dfs.pop() {
            scc_members.push(u);
            let start_e = rev_offsets[u];
            let end_e = rev_offsets[u + 1];
            for &prev in &rev_edges[start_e..end_e] {
                if std::mem::replace(&mut unassigned[prev], false) {
                    dfs.push(prev);
                }
            }
        }
        scc_bounds.push(scc_members.len());
    }

    // Reversing Kosaraju's topological order yields reverse topological order
    // (sinks first), matching Tarjan's order.
    for window in scc_bounds.windows(2).rev() {
        visit(&scc_members[window[0]..window[1]]);
    }
}

/// Solve maximum depth per fragment node given `(own_depth, edges)` where each
/// edge is `(target_frag_id, relative_depth_at_spread)`.
pub(crate) fn solve_fragment_depths(nodes: &[(usize, Vec<(usize, usize)>)]) -> Vec<usize> {
    let mut depths = vec![0usize; nodes.len()];
    let mut in_scc: Vec<bool> = Vec::new();

    for_each_scc_reverse_topo(nodes, |scc| {
        let is_cyclic = scc.len() > 1
            || (scc.len() == 1 && nodes[scc[0]].1.iter().any(|&(target, _)| target == scc[0]));

        if !is_cyclic {
            let u = scc[0];
            let mut best = nodes[u].0;
            for &(target, rel_depth) in &nodes[u].1 {
                best = best.max(rel_depth.saturating_add(depths[target]));
            }
            depths[u] = best;
            return;
        }

        if in_scc.is_empty() {
            in_scc.resize(nodes.len(), false);
        }

        // Cyclic SCC: compute an order-independent, O(V + E) upper bound across
        // all simple paths inside the component without poisoning memo entries.
        for &u in scc {
            in_scc[u] = true;
        }

        let mut scc_base = 0usize;
        let mut scc_internal_edges = 0usize;
        for &u in scc {
            let mut base = nodes[u].0;
            let mut max_internal = 0usize;
            for &(target, rel_depth) in &nodes[u].1 {
                if in_scc[target] {
                    max_internal = max_internal.max(rel_depth);
                } else {
                    base = base.max(rel_depth.saturating_add(depths[target]));
                }
            }
            scc_base = scc_base.max(base);
            scc_internal_edges = scc_internal_edges.saturating_add(max_internal);
        }

        let scc_depth = scc_base.saturating_add(scc_internal_edges);
        for &u in scc {
            depths[u] = scc_depth;
            in_scc[u] = false;
        }
    });

    depths
}

/// Iteratively collect `own_depth` and fragment spread edges `(target, rel_depth)`
/// from a single selection set.
fn collect_depth_indexed(
    root: &ast::SelectionSet,
    frag_ids: &HashMap<&str, usize>,
    ignore_introspection: bool,
    edges: &mut Vec<(usize, usize)>,
) -> usize {
    let mut max_depth = 0usize;
    let mut stack = InlineStack::<(&ast::SelectionSet, usize), 32>::new((root, 0));
    stack.push((root, 0));

    while let Some((ss, depth)) = stack.pop() {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    if ignore_introspection && field.name.as_str().starts_with("__") {
                        continue;
                    }
                    let next = depth.saturating_add(1);
                    if next > max_depth {
                        max_depth = next;
                    }
                    if let Some(sub) = &field.selection_set {
                        stack.push((sub, next));
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    stack.push((&inline_frag.selection_set, depth));
                }
                ast::Selection::FragmentSpread(spread) => {
                    if let Some(&target) = frag_ids.get(spread.fragment_name.as_str()) {
                        edges.push((target, depth));
                    }
                }
            }
        }
    }
    max_depth
}

/// Work item for the single-pass iterative DAG depth walk.
#[derive(Clone, Copy)]
enum DepthWork<'d> {
    /// Remaining selections in a selection set at `depth` relative to the
    /// current fragment (or operation) root.
    Sels(&'d [ast::Selection], usize),
    /// Boundary finishing fragment `id`: record `cur_max` in `memo[id]` and
    /// restore the enclosing fragment's `saved_max` updated with `rel_depth + cur_max`.
    EndFrag {
        id: usize,
        rel_depth: usize,
        saved_max: usize,
    },
}

/// Strictly iterative single-pass depth measurement for acyclic fragment graphs
/// (every valid GraphQL document).
///
/// Zero heap allocations for up to 24 reachable fragments and stack depth `<= 24`.
/// Returns `None` if a fragment cycle is encountered so the caller can fall back
/// to the order-independent cyclic SCC solver.
fn measure_selection_set_dag<'d, const IGNORE_INTROSPECTION: bool, F>(
    root: &'d ast::SelectionSet,
    memo: &mut FragMemo,
    mut lookup: F,
) -> Option<usize>
where
    F: FnMut(&str) -> Option<&'d ast::FragmentDefinition>,
{
    let mut stack = InlineStack::<DepthWork<'d>, 24>::new(DepthWork::Sels(&[], 0));
    stack.push(DepthWork::Sels(&root.selections, 0));
    let mut cur_max = 0usize;

    while let Some(work) = stack.pop() {
        match work {
            DepthWork::EndFrag {
                id,
                rel_depth,
                saved_max,
            } => {
                let frag_depth = cur_max;
                memo.set_done(id, frag_depth);
                cur_max = saved_max.max(rel_depth.saturating_add(frag_depth));
            }
            DepthWork::Sels(sels, depth) => {
                let mut i = 0;
                while i < sels.len() {
                    let sel = &sels[i];
                    i += 1;
                    match sel {
                        ast::Selection::Field(field) => {
                            if IGNORE_INTROSPECTION && field.name.as_str().starts_with("__") {
                                continue;
                            }
                            let next = depth.saturating_add(1);
                            if next > cur_max {
                                cur_max = next;
                            }
                            if let Some(sub) = &field.selection_set {
                                stack.push(DepthWork::Sels(&sub.selections, next));
                            }
                        }
                        ast::Selection::InlineFragment(inline_frag) => {
                            stack.push(DepthWork::Sels(
                                &inline_frag.selection_set.selections,
                                depth,
                            ));
                        }
                        ast::Selection::FragmentSpread(spread) => {
                            let Some(frag) = lookup(spread.fragment_name.as_str()) else {
                                continue;
                            };
                            let ptr = std::ptr::from_ref(frag).addr();
                            if let Some(state) = memo.get(ptr) {
                                match state {
                                    FragMetricState::Done(frag_depth) => {
                                        cur_max = cur_max.max(depth.saturating_add(frag_depth));
                                    }
                                    FragMetricState::Visiting => return None,
                                }
                            } else {
                                let id = memo.insert_visiting(ptr);
                                if i < sels.len() {
                                    stack.push(DepthWork::Sels(&sels[i..], depth));
                                }
                                stack.push(DepthWork::EndFrag {
                                    id,
                                    rel_depth: depth,
                                    saved_max: cur_max,
                                });
                                cur_max = 0;
                                stack.push(DepthWork::Sels(&frag.selection_set.selections, 0));
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    Some(cur_max)
}

/// Measure the maximum selection depth across all operations in `document`.
///
/// Strictly iterative; matches [`crate::MaxDepthInstrumentation::measure_document`].
pub(crate) fn measure_document_depth(
    document: &ast::Document,
    ignore_introspection: bool,
) -> usize {
    let frags = FragTable::from_document(document);
    if frags.is_empty() {
        let mut max_seen = 0usize;
        for def in &document.definitions {
            if let ast::Definition::Operation(op) = def {
                let d = measure_selection_set_plain(&op.selection_set, ignore_introspection);
                max_seen = max_seen.max(d);
            }
        }
        return max_seen;
    }

    // Fast path: single-pass iterative DAG walk shared across operations
    // (zero heap allocations for <= 16 fragments). Falls back to the cyclic SCC
    // solver only if a fragment cycle is encountered.
    let mut memo = FragMemo::new();
    let mut max_seen = 0usize;
    let mut had_cycle = false;
    for def in &document.definitions {
        if let ast::Definition::Operation(op) = def {
            let res = if ignore_introspection {
                measure_selection_set_dag::<true, _>(&op.selection_set, &mut memo, |name| {
                    frags.get(name)
                })
            } else {
                measure_selection_set_dag::<false, _>(&op.selection_set, &mut memo, |name| {
                    frags.get(name)
                })
            };
            if let Some(d) = res {
                max_seen = max_seen.max(d);
            } else {
                had_cycle = true;
                break;
            }
        }
    }
    if !had_cycle {
        return max_seen;
    }

    measure_document_depth_cyclic(document, ignore_introspection)
}

#[cold]
fn measure_document_depth_cyclic(document: &ast::Document, ignore_introspection: bool) -> usize {
    let mut defs: Vec<&ast::FragmentDefinition> = Vec::new();
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    for def in &document.definitions {
        if let ast::Definition::Fragment(frag) = def
            && !by_name.contains_key(frag.name.as_str())
        {
            let id = defs.len();
            by_name.insert(frag.name.as_str(), id);
            defs.push(frag);
        }
    }

    let frag_nodes: Vec<(usize, Vec<(usize, usize)>)> = defs
        .iter()
        .map(|frag| {
            let mut edges = Vec::new();
            let own_depth = collect_depth_indexed(
                &frag.selection_set,
                &by_name,
                ignore_introspection,
                &mut edges,
            );
            (own_depth, edges)
        })
        .collect();

    let frag_depths = solve_fragment_depths(&frag_nodes);

    let mut max_seen = 0usize;
    let mut edges = Vec::new();
    for def in &document.definitions {
        if let ast::Definition::Operation(op) = def {
            edges.clear();
            let own_depth = collect_depth_indexed(
                &op.selection_set,
                &by_name,
                ignore_introspection,
                &mut edges,
            );
            let mut op_depth = own_depth;
            for &(target, rel_depth) in &edges {
                op_depth = op_depth.max(rel_depth.saturating_add(frag_depths[target]));
            }
            max_seen = max_seen.max(op_depth);
        }
    }
    max_seen
}

/// Zero-allocation depth walk for a selection set with no fragment spreads.
fn measure_selection_set_plain(root: &ast::SelectionSet, ignore_introspection: bool) -> usize {
    let mut max_depth = 0usize;
    let mut stack = InlineStack::<(&ast::SelectionSet, usize), 16>::new((root, 0));
    stack.push((root, 0));

    while let Some((ss, depth)) = stack.pop() {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    if ignore_introspection && field.name.as_str().starts_with("__") {
                        continue;
                    }
                    let next = depth.saturating_add(1);
                    if next > max_depth {
                        max_depth = next;
                    }
                    if let Some(sub) = &field.selection_set {
                        stack.push((sub, next));
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    stack.push((&inline_frag.selection_set, depth));
                }
                ast::Selection::FragmentSpread(_) => {}
            }
        }
    }
    max_depth
}

/// Measure the maximum selection depth of a single selected `operation` against
/// `fragments`.
///
/// Uses a zero-allocation iterative walk for fragment-free operations and a
/// single-pass iterative DAG solver (zero heap allocations for up to 24
/// reachable fragments and stack depth `<= 24`) for acyclic fragment graphs,
/// falling back to the iterative O(V + E) cyclic SCC solver only when a cycle
/// is encountered.
pub(crate) fn measure_operation_depth<'d, S: BuildHasher>(
    operation: &'d ast::OperationDefinition,
    fragments: &HashMap<String, &'d ast::FragmentDefinition, S>,
) -> usize {
    if fragments.is_empty() {
        return measure_selection_set_plain(&operation.selection_set, false);
    }

    let mut memo = FragMemo::new();
    if let Some(depth) =
        measure_selection_set_dag::<false, _>(&operation.selection_set, &mut memo, |name| {
            fragments.get(name).copied()
        })
    {
        return depth;
    }

    measure_operation_depth_cyclic(operation, fragments)
}

#[cold]
fn measure_operation_depth_cyclic<'d, S: BuildHasher>(
    operation: &'d ast::OperationDefinition,
    fragments: &HashMap<String, &'d ast::FragmentDefinition, S>,
) -> usize {
    let mut by_name: HashMap<&'d str, usize> = HashMap::new();
    let mut defs: Vec<&'d ast::FragmentDefinition> = Vec::new();
    let mut op_edges: Vec<(usize, usize)> = Vec::new();

    let intern = |name: &str,
                  by_name: &mut HashMap<&'d str, usize>,
                  defs: &mut Vec<&'d ast::FragmentDefinition>|
     -> Option<usize> {
        if let Some(&id) = by_name.get(name) {
            return Some(id);
        }
        let &frag = fragments.get(name)?;
        let id = defs.len();
        by_name.insert(frag.name.as_str(), id);
        defs.push(frag);
        Some(id)
    };

    let mut own_depth = 0usize;
    let mut walk_stack =
        InlineStack::<(&ast::SelectionSet, usize), 32>::new((&operation.selection_set, 0));
    walk_stack.push((&operation.selection_set, 0));
    while let Some((ss, depth)) = walk_stack.pop() {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    let next = depth.saturating_add(1);
                    if next > own_depth {
                        own_depth = next;
                    }
                    if let Some(sub) = &field.selection_set {
                        walk_stack.push((sub, next));
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    walk_stack.push((&inline_frag.selection_set, depth));
                }
                ast::Selection::FragmentSpread(spread) => {
                    let target_name = spread.fragment_name.as_str();
                    if let Some(target_id) = intern(target_name, &mut by_name, &mut defs) {
                        op_edges.push((target_id, depth));
                    }
                }
            }
        }
    }

    // Expand reachable fragments BFS-style as `defs` grows.
    let mut frag_nodes: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
    let mut idx = 0usize;
    while idx < defs.len() {
        let frag = defs[idx];
        let mut frag_own = 0usize;
        let mut edges: Vec<(usize, usize)> = Vec::new();
        walk_stack.push((&frag.selection_set, 0));
        while let Some((ss, depth)) = walk_stack.pop() {
            for sel in &ss.selections {
                match sel {
                    ast::Selection::Field(field) => {
                        let next = depth.saturating_add(1);
                        if next > frag_own {
                            frag_own = next;
                        }
                        if let Some(sub) = &field.selection_set {
                            walk_stack.push((sub, next));
                        }
                    }
                    ast::Selection::InlineFragment(inline_frag) => {
                        walk_stack.push((&inline_frag.selection_set, depth));
                    }
                    ast::Selection::FragmentSpread(spread) => {
                        let target_name = spread.fragment_name.as_str();
                        if let Some(target_id) = intern(target_name, &mut by_name, &mut defs) {
                            edges.push((target_id, depth));
                        }
                    }
                }
            }
        }
        frag_nodes.push((frag_own, edges));
        idx += 1;
    }

    let frag_depths = solve_fragment_depths(&frag_nodes);
    let mut op_depth = own_depth;
    for (target, rel_depth) in op_edges {
        op_depth = op_depth.max(rel_depth.saturating_add(frag_depths[target]));
    }
    op_depth
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    #[test]
    fn sccs_reverse_topo_handles_long_chains_iteratively() {
        let n = 20_000;
        let mut nodes: Vec<(usize, Vec<(usize, usize)>)> = Vec::with_capacity(n);
        for i in 0..n - 1 {
            nodes.push((1, vec![(i + 1, 1)]));
        }
        nodes.push((1, Vec::new()));

        let depths = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || solve_fragment_depths(&nodes))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(depths[0], n);
        assert_eq!(depths[n - 1], 1);
    }

    #[test]
    fn measure_operation_depth_handles_long_fragment_chain() {
        let mut src = String::from("{ kid { ...F0 } }\n");
        for i in 0..5_000 {
            let _ = writeln!(src, "fragment F{i} on Node {{ kid {{ ...F{} }} }}", i + 1);
        }
        src.push_str("fragment F5000 on Node { a }\n");

        let depth = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(move || {
                let doc = artemis_parser::parse(&src).into_result().unwrap();
                let mut frags = HashMap::new();
                let mut op = None;
                for def in &doc.definitions {
                    match def {
                        ast::Definition::Operation(o) => op = Some(o),
                        ast::Definition::Fragment(f) => {
                            frags.insert(f.name.as_str().to_owned(), f);
                        }
                        _ => {}
                    }
                }
                measure_operation_depth(op.unwrap(), &frags)
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(depth, 5_002);
    }

    #[test]
    fn dag_depth_matches_cyclic_scc_on_diamonds_spills_and_cycles() {
        let cases = [
            // Diamond DAG with mixed own fields + spreads at different depths.
            (
                "{ a { b { ...F1 } } ...F2 }\n\
                 fragment F1 on T { c { ...F3 } d }\n\
                 fragment F2 on T { ...F1 ...F3 }\n\
                 fragment F3 on T { e { f } }",
                false,
            ),
            // Introspection filtering across spreads.
            (
                "{ __schema { types { ...F1 } } a { ...F1 } }\n\
                 fragment F1 on T { __typename b { c } }",
                true,
            ),
            // Self-cycle and mutual cycle with outgoing acyclic tail.
            (
                "{ a { ...A } }\n\
                 fragment A on T { b { ...B } }\n\
                 fragment B on T { c { ...A } d { ...C } }\n\
                 fragment C on T { e { f } }",
                false,
            ),
            // Multiple operations where only the second triggers a cycle.
            (
                "query Ok { ...Leaf }\n\
                 query Cyc { ...A }\n\
                 fragment Leaf on T { a { b } }\n\
                 fragment A on T { x { ...B } }\n\
                 fragment B on T { y { ...A } }",
                false,
            ),
        ];

        for (src, ignore_intro) in cases {
            let doc = artemis_parser::parse(src).into_result().unwrap();
            let dag = measure_document_depth(&doc, ignore_intro);
            let scc = measure_document_depth_cyclic(&doc, ignore_intro);
            assert_eq!(dag, scc, "document depth mismatch for:\n{src}");

            if !ignore_intro {
                let mut frags = HashMap::new();
                for def in &doc.definitions {
                    if let ast::Definition::Fragment(f) = def {
                        frags.insert(f.name.as_str().to_owned(), f);
                    }
                }
                for def in &doc.definitions {
                    if let ast::Definition::Operation(op) = def {
                        assert_eq!(
                            measure_operation_depth(op, &frags),
                            measure_operation_depth_cyclic(op, &frags),
                            "operation depth mismatch for:\n{src}"
                        );
                    }
                }
            }
        }

        // > 24 fragments (spills both FragTable and FragMemo to HashMap).
        let mut wide = String::from("{ a { ...F0 ...F1 } }\n");
        for i in 0..40 {
            let _ = writeln!(
                wide,
                "fragment F{i} on T {{ k {{ ...F{} ...F{} }} }}",
                i + 1,
                (i + 2).min(40)
            );
        }
        wide.push_str("fragment F40 on T { leaf }\n");
        let doc = artemis_parser::parse(&wide).into_result().unwrap();
        assert_eq!(
            measure_document_depth(&doc, false),
            measure_document_depth_cyclic(&doc, false)
        );
        let mut frags = HashMap::new();
        let mut op = None;
        for def in &doc.definitions {
            match def {
                ast::Definition::Operation(o) => op = Some(o),
                ast::Definition::Fragment(f) => {
                    frags.insert(f.name.as_str().to_owned(), f);
                }
                _ => {}
            }
        }
        assert_eq!(
            measure_operation_depth(op.unwrap(), &frags),
            measure_operation_depth_cyclic(op.unwrap(), &frags)
        );
    }
}
