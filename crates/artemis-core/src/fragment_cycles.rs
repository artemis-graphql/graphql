//! Fragment cycles in documents executed without validation.
//!
//! Validation rejects every fragment cycle (`NoFragmentCycles`). With
//! validation off (`ExecutionRequest::validate = false`) the executor sees
//! them, and handles them in one of two ways:
//!
//! - A cycle that stays within one selection set (`fragment F on Query { a
//!   ...F }`, deferred or not) is expanded once: field collection skips a
//!   fragment already visited (spec `CollectFields`), and a deferred spread
//!   of a fragment that is being expanded (see
//!   `incremental::plan::Collector`). The collected fields are finite.
//! - A cycle that passes through a field (`fragment F on O { kid { ...F } }`)
//!   is a new collection at every level, so the operation has no finite
//!   expansion: executing it would recurse as long as the resolvers return
//!   objects, until the stack overflows. [`cycle_through_field`] finds such a
//!   cycle among the fragments the operation reaches, and the request is
//!   rejected before execution with validation's error for it.
//!
//! Everything here is iterative: an unvalidated document may be arbitrarily
//! deep.

use std::collections::HashMap;

use artemis_parser as ast;

use crate::depth::InlineStack;
use crate::error::{ErrorLocation, GraphQLError};

/// A spread from a fragment (or the operation) to `target`.
#[derive(Clone, Copy)]
struct Edge<'d> {
    target: usize,
    /// The spread sits below a field of the spreading selection set.
    through_field: bool,
    spread: &'d ast::FragmentSpread,
}

/// Fast name -> dense fragment index lookup: linear scan for small documents
/// (zero allocations), `HashMap` for larger ones.
enum FragIds<'d> {
    Linear(&'d [&'d ast::FragmentDefinition]),
    Map(HashMap<&'d str, usize>),
}

impl<'d> FragIds<'d> {
    const LINEAR_LIMIT: usize = 24;

    fn new(defs: &'d [&'d ast::FragmentDefinition]) -> Self {
        if defs.len() <= Self::LINEAR_LIMIT {
            Self::Linear(defs)
        } else {
            Self::Map(
                defs.iter()
                    .enumerate()
                    .map(|(i, f)| (f.name.as_str(), i))
                    .collect(),
            )
        }
    }

    #[inline]
    fn get(&self, name: &str) -> Option<usize> {
        match self {
            Self::Linear(defs) => defs.iter().position(|f| f.name.as_str() == name),
            Self::Map(map) => map.get(name).copied(),
        }
    }
}

/// Flat CSR storage for fragment spread edges: keeps up to 64 edges inline on
/// the stack (zero heap allocations for normal documents) and spills to a `Vec`
/// only when a document has more spreads.
#[allow(clippy::large_enum_variant)]
enum EdgeBuf<'d> {
    Inline {
        buf: [Option<Edge<'d>>; 64],
        len: usize,
    },
    Heap(Vec<Edge<'d>>),
}

impl<'d> EdgeBuf<'d> {
    const fn new() -> Self {
        Self::Inline {
            buf: [None; 64],
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => *len,
            Self::Heap(v) => v.len(),
        }
    }

    #[inline]
    fn push(&mut self, edge: Edge<'d>) {
        match self {
            Self::Inline { buf, len } if *len < buf.len() => {
                buf[*len] = Some(edge);
                *len += 1;
            }
            Self::Inline { buf, len } => {
                let mut v = Vec::with_capacity(*len * 2);
                for slot in &buf[..*len] {
                    if let Some(e) = *slot {
                        v.push(e);
                    }
                }
                v.push(edge);
                *self = Self::Heap(v);
            }
            Self::Heap(v) => v.push(edge),
        }
    }

    #[inline]
    fn get(&self, idx: usize) -> Edge<'d> {
        match self {
            Self::Inline { buf, .. } => buf[idx].expect("in-bounds inline edge"),
            Self::Heap(v) => v[idx],
        }
    }
}

/// Visit every fragment spread in `ss` (inline fragments are transparent;
/// fields set `through_field`), in document order, reusing `stack`.
fn visit_spreads<'d>(
    ss: &'d ast::SelectionSet,
    ids: &FragIds<'d>,
    stack: &mut InlineStack<(&'d [ast::Selection], bool), 32>,
    mut on_edge: impl FnMut(Edge<'d>),
) {
    if ss.selections.is_empty() {
        return;
    }
    stack.push((&ss.selections, false));
    while let Some((mut slice, through_field)) = stack.pop() {
        while let Some((sel, rest)) = slice.split_first() {
            match sel {
                ast::Selection::Field(field) => {
                    if let Some(sub) = &field.selection_set
                        && !sub.selections.is_empty()
                    {
                        if !rest.is_empty() {
                            stack.push((rest, through_field));
                        }
                        slice = &sub.selections;
                        // Descend with `through_field = true`: if `through_field`
                        // was false, push and pop so the outer `through_field`
                        // variable updates cleanly.
                        if !through_field {
                            stack.push((slice, true));
                            break;
                        }
                        continue;
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    if !inline.selection_set.selections.is_empty() {
                        if !rest.is_empty() {
                            stack.push((rest, through_field));
                        }
                        slice = &inline.selection_set.selections;
                        continue;
                    }
                }
                ast::Selection::FragmentSpread(spread) => {
                    if let Some(target) = ids.get(spread.fragment_name.as_str()) {
                        on_edge(Edge {
                            target,
                            through_field,
                            spread,
                        });
                    }
                }
            }
            slice = rest;
        }
    }
}

/// The error for the first fragment cycle that passes through a field among
/// the fragments `operation` reaches, if any.
///
/// `fragments` is the executor's fragment index (the definition each name
/// resolves to); `document` gives a deterministic order.
#[allow(clippy::too_many_lines)]
pub(crate) fn cycle_through_field<S: std::hash::BuildHasher>(
    document: &ast::Document,
    operation: &ast::OperationDefinition,
    fragments: &HashMap<String, &ast::FragmentDefinition, S>,
    source: Option<&str>,
) -> Option<GraphQLError> {
    // A cycle through a field needs a fragment with a spread below a field;
    // most documents have none (zero heap allocations for normal depths).
    let mut scan_stack = InlineStack::<(&[ast::Selection], bool), 32>::new((&[], false));
    let any_below_field = fragments.values().any(|frag| {
        if frag.selection_set.selections.is_empty() {
            return false;
        }
        scan_stack.push((&frag.selection_set.selections, false));
        let mut found = false;
        while let Some((slice, below_field)) = scan_stack.pop() {
            for sel in slice {
                match sel {
                    ast::Selection::Field(field) => {
                        if let Some(sub) = &field.selection_set
                            && !sub.selections.is_empty()
                        {
                            scan_stack.push((&sub.selections, true));
                        }
                    }
                    ast::Selection::InlineFragment(inline) => {
                        if !inline.selection_set.selections.is_empty() {
                            scan_stack.push((&inline.selection_set.selections, below_field));
                        }
                    }
                    ast::Selection::FragmentSpread(_) if below_field => {
                        found = true;
                        break;
                    }
                    ast::Selection::FragmentSpread(_) => {}
                }
            }
            if found {
                break;
            }
        }
        while scan_stack.pop().is_some() {}
        found
    });
    if !any_below_field {
        return None;
    }

    // The fragments the executor uses, in document order.
    let mut inline_defs: [&ast::FragmentDefinition; 32] =
        [fragments.values().next().copied().expect("non-empty"); 32];
    let mut heap_defs: Vec<&ast::FragmentDefinition> = if fragments.len() > 32 {
        Vec::with_capacity(fragments.len())
    } else {
        Vec::new()
    };
    let mut n = 0usize;
    for def in &document.definitions {
        if let ast::Definition::Fragment(frag) = def
            && fragments
                .get(frag.name.as_str())
                .is_some_and(|f| std::ptr::eq(*f, frag))
        {
            if fragments.len() > 32 {
                heap_defs.push(frag);
            } else {
                inline_defs[n] = frag;
                n += 1;
            }
        }
    }
    let defs: &[&ast::FragmentDefinition] = if fragments.len() > 32 {
        &heap_defs
    } else {
        &inline_defs[..n]
    };
    let n = defs.len();
    let ids = FragIds::new(defs);

    // Build flat CSR adjacency list in document order.
    let mut inline_offsets = [0usize; 33];
    let mut heap_offsets = if n > 32 {
        vec![0usize; n + 1]
    } else {
        Vec::new()
    };
    let offsets: &mut [usize] = if n > 32 {
        &mut heap_offsets
    } else {
        &mut inline_offsets[..=n]
    };
    let mut edges = EdgeBuf::new();
    for (i, def) in defs.iter().enumerate() {
        offsets[i] = edges.len();
        visit_spreads(&def.selection_set, &ids, &mut scan_stack, |e| {
            edges.push(e);
        });
    }
    offsets[n] = edges.len();

    // Fast acyclic check on the reachable subgraph from `operation` via
    // iterative 3-color DFS (0 = unvisited, 1 = visiting, 2 = visited).
    // Any cycle reachable from `operation` lies wholly within the reachable
    // subgraph, so if no back-edge is seen, there is no cycle at all.
    let mut inline_color = [0u8; 64];
    let mut heap_color = if n > 64 { vec![0u8; n] } else { Vec::new() };
    let color: &mut [u8] = if n > 64 {
        &mut heap_color
    } else {
        &mut inline_color[..n]
    };
    let mut roots = InlineStack::<usize, 32>::new(0);
    visit_spreads(&operation.selection_set, &ids, &mut scan_stack, |e| {
        roots.push(e.target);
    });
    let mut dfs_stack = InlineStack::<(usize, usize), 64>::new((0, 0));
    let mut has_cycle = false;
    while let Some(root) = roots.pop() {
        if color[root] != 0 {
            continue;
        }
        color[root] = 1;
        dfs_stack.push((root, offsets[root]));
        while let Some(&mut (node, ref mut cursor)) = dfs_stack.last_mut() {
            if *cursor < offsets[node + 1] {
                let target = edges.get(*cursor).target;
                *cursor += 1;
                match color[target] {
                    0 => {
                        color[target] = 1;
                        dfs_stack.push((target, offsets[target]));
                    }
                    1 => {
                        has_cycle = true;
                        // Still finish marking every reachable node.
                    }
                    _ => {}
                }
            } else {
                color[node] = 2;
                dfs_stack.pop();
            }
        }
    }
    if !has_cycle {
        return None;
    }

    // Slow path (a cycle exists among reachable fragments): run Kosaraju SCC on
    // the CSR graph and report the exact first `through_field` cycle in
    // document order.
    let scc = strongly_connected(n, offsets, &edges);
    for from in 0..n {
        if color[from] == 0 {
            continue;
        }
        for edge_idx in offsets[from]..offsets[from + 1] {
            let edge = edges.get(edge_idx);
            if edge.through_field && scc[edge.target] == scc[from] {
                return Some(cycle_error(defs, offsets, &edges, edge, from, source));
            }
        }
    }
    None
}

/// `Cannot spread fragment "T" within itself via A, B.`, as validation
/// reports it, for the cycle closed by `edge` (from `from` to its target).
#[cold]
#[inline(never)]
fn cycle_error(
    defs: &[&ast::FragmentDefinition],
    offsets: &[usize],
    edges: &EdgeBuf<'_>,
    edge: Edge<'_>,
    from: usize,
    source: Option<&str>,
) -> GraphQLError {
    // Shortest path target -> from (both are in one component).
    let target = edge.target;
    let mut prev: Vec<Option<usize>> = vec![None; defs.len()];
    let mut queue = std::collections::VecDeque::from([target]);
    let mut seen = vec![false; defs.len()];
    seen[target] = true;
    while let Some(f) = queue.pop_front() {
        if f == from {
            break;
        }
        for edge_idx in offsets[f]..offsets[f + 1] {
            let e = edges.get(edge_idx);
            if !std::mem::replace(&mut seen[e.target], true) {
                prev[e.target] = Some(f);
                queue.push_back(e.target);
            }
        }
    }
    let mut via = Vec::new();
    let mut at = from;
    while at != target {
        via.push(defs[at].name.as_str());
        at = prev[at].expect("from is reachable from target");
    }
    via.reverse();
    let name = defs[target].name.as_str();
    let message = if via.is_empty() {
        format!("Cannot spread fragment \"{name}\" within itself.")
    } else {
        format!(
            "Cannot spread fragment \"{name}\" within itself via {}.",
            via.join(", ")
        )
    };
    let mut error = GraphQLError::new(message);
    if let Some(src) = source {
        error
            .locations
            .push(ErrorLocation::from_span(src, edge.spread.span));
    }
    error
}

/// Component index of every node (iterative Kosaraju over CSR edges).
#[cold]
#[inline(never)]
fn strongly_connected(n: usize, offsets: &[usize], edges: &EdgeBuf<'_>) -> Vec<usize> {
    // 1. Finish order.
    let mut order = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    let mut dfs_stack: Vec<(usize, usize)> = Vec::new();
    for start in 0..n {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        dfs_stack.push((start, offsets[start]));
        while let Some(&mut (node, ref mut cursor)) = dfs_stack.last_mut() {
            if *cursor < offsets[node + 1] {
                let target = edges.get(*cursor).target;
                *cursor += 1;
                if !std::mem::replace(&mut visited[target], true) {
                    dfs_stack.push((target, offsets[target]));
                }
            } else {
                order.push(node);
                dfs_stack.pop();
            }
        }
    }
    // 2. Components on the reversed graph (CSR), in reverse finish order.
    let mut rev_offsets = vec![0usize; n + 1];
    for i in 0..edges.len() {
        rev_offsets[edges.get(i).target + 1] += 1;
    }
    for i in 0..n {
        rev_offsets[i + 1] += rev_offsets[i];
    }
    let mut rev_cursor = rev_offsets.clone();
    let mut rev_edges = vec![0usize; edges.len()];
    for from in 0..n {
        for edge_idx in offsets[from]..offsets[from + 1] {
            let target = edges.get(edge_idx).target;
            let pos = rev_cursor[target];
            rev_edges[pos] = from;
            rev_cursor[target] = pos + 1;
        }
    }

    let mut comp = vec![usize::MAX; n];
    let mut count = 0;
    let mut rev_stack: Vec<usize> = Vec::new();
    for &start in order.iter().rev() {
        if comp[start] != usize::MAX {
            continue;
        }
        comp[start] = count;
        rev_stack.push(start);
        while let Some(node) = rev_stack.pop() {
            for &p in &rev_edges[rev_offsets[node]..rev_offsets[node + 1]] {
                if comp[p] == usize::MAX {
                    comp[p] = count;
                    rev_stack.push(p);
                }
            }
        }
        count += 1;
    }
    comp
}
