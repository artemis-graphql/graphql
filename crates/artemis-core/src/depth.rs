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

/// Compute strongly connected components of a directed graph in reverse
/// topological order (sinks first), iteratively in O(V + E) time.
///
/// Each entry `nodes[u]` is `(payload, edges)` where each edge is
/// `(target, weight)`.
pub(crate) fn sccs_reverse_topo(nodes: &[(usize, Vec<(usize, usize)>)]) -> Vec<Vec<usize>> {
    let n = nodes.len();
    if n == 0 {
        return Vec::new();
    }

    // 1. Iterative DFS finish order on the forward graph (Kosaraju pass 1).
    let mut order = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    let mut stack: Vec<(usize, usize)> = Vec::new();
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

    // 2. Reversed adjacency lists.
    let mut reversed: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (from, (_, edges)) in nodes.iter().enumerate() {
        for &(target, _) in edges {
            reversed[target].push(from);
        }
    }

    // 3. Components on the reversed graph in reverse finish order (Kosaraju pass 2).
    // This produces SCCs in topological order (sources first); reversing at the
    // end yields reverse topological order (sinks first), matching Tarjan's order.
    let mut assigned = vec![false; n];
    let mut sccs: Vec<Vec<usize>> = Vec::new();
    let mut dfs: Vec<usize> = Vec::new();
    for &start in order.iter().rev() {
        if assigned[start] {
            continue;
        }
        assigned[start] = true;
        dfs.push(start);
        let mut component = Vec::new();
        while let Some(u) = dfs.pop() {
            component.push(u);
            for &prev in &reversed[u] {
                if !std::mem::replace(&mut assigned[prev], true) {
                    dfs.push(prev);
                }
            }
        }
        sccs.push(component);
    }

    sccs.reverse();
    sccs
}

/// Solve maximum depth per fragment node given `(own_depth, edges)` where each
/// edge is `(target_frag_id, relative_depth_at_spread)`.
pub(crate) fn solve_fragment_depths(nodes: &[(usize, Vec<(usize, usize)>)]) -> Vec<usize> {
    let mut depths = vec![0usize; nodes.len()];
    let mut in_scc = vec![false; nodes.len()];

    for scc in sccs_reverse_topo(nodes) {
        let is_cyclic = scc.len() > 1
            || (scc.len() == 1 && nodes[scc[0]].1.iter().any(|&(target, _)| target == scc[0]));

        if !is_cyclic {
            let u = scc[0];
            let mut best = nodes[u].0;
            for &(target, rel_depth) in &nodes[u].1 {
                best = best.max(rel_depth.saturating_add(depths[target]));
            }
            depths[u] = best;
            continue;
        }

        // Cyclic SCC: compute an order-independent, O(V + E) upper bound across
        // all simple paths inside the component without poisoning memo entries.
        for &u in &scc {
            in_scc[u] = true;
        }

        let mut scc_base = 0usize;
        let mut scc_internal_edges = 0usize;
        for &u in &scc {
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
        for &u in &scc {
            depths[u] = scc_depth;
            in_scc[u] = false;
        }
    }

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
    let mut inline = [(root, 0usize); 16];
    let mut inline_len = 1usize;
    let mut overflow: Vec<(&ast::SelectionSet, usize)> = Vec::new();

    while let Some((ss, depth)) = if let Some(top) = overflow.pop() {
        Some(top)
    } else if inline_len > 0 {
        inline_len -= 1;
        Some(inline[inline_len])
    } else {
        None
    } {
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
                        if inline_len < inline.len() {
                            inline[inline_len] = (sub, next);
                            inline_len += 1;
                        } else {
                            overflow.push((sub, next));
                        }
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    if inline_len < inline.len() {
                        inline[inline_len] = (&inline_frag.selection_set, depth);
                        inline_len += 1;
                    } else {
                        overflow.push((&inline_frag.selection_set, depth));
                    }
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

/// Measure the maximum selection depth across all operations in `document`.
///
/// Strictly iterative; matches [`crate::MaxDepthInstrumentation::measure_document`].
pub(crate) fn measure_document_depth(
    document: &ast::Document,
    ignore_introspection: bool,
) -> usize {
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

    if defs.is_empty() {
        let mut max_seen = 0usize;
        for def in &document.definitions {
            if let ast::Definition::Operation(op) = def {
                let d = measure_selection_set_plain(&op.selection_set, ignore_introspection);
                max_seen = max_seen.max(d);
            }
        }
        return max_seen;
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
    let mut inline = [(root, 0usize); 16];
    let mut inline_len = 1usize;
    let mut overflow: Vec<(&ast::SelectionSet, usize)> = Vec::new();

    while let Some((ss, depth)) = if let Some(top) = overflow.pop() {
        Some(top)
    } else if inline_len > 0 {
        inline_len -= 1;
        Some(inline[inline_len])
    } else {
        None
    } {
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
                        if inline_len < inline.len() {
                            inline[inline_len] = (sub, next);
                            inline_len += 1;
                        } else {
                            overflow.push((sub, next));
                        }
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    if inline_len < inline.len() {
                        inline[inline_len] = (&inline_frag.selection_set, depth);
                        inline_len += 1;
                    } else {
                        overflow.push((&inline_frag.selection_set, depth));
                    }
                }
                ast::Selection::FragmentSpread(_) => {}
            }
        }
    }
    max_depth
}

/// Measure a selection set assuming no nested spreads; returns `None` if a
/// `FragmentSpread` is encountered (caller falls back to the fragment graph).
fn measure_leaf_fragment(root: &ast::SelectionSet) -> Option<usize> {
    let mut max_depth = 0usize;
    let mut inline = [(root, 0usize); 16];
    let mut inline_len = 1usize;
    let mut overflow: Vec<(&ast::SelectionSet, usize)> = Vec::new();

    while let Some((ss, depth)) = if let Some(top) = overflow.pop() {
        Some(top)
    } else if inline_len > 0 {
        inline_len -= 1;
        Some(inline[inline_len])
    } else {
        None
    } {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    let next = depth.saturating_add(1);
                    if next > max_depth {
                        max_depth = next;
                    }
                    if let Some(sub) = &field.selection_set {
                        if inline_len < inline.len() {
                            inline[inline_len] = (sub, next);
                            inline_len += 1;
                        } else {
                            overflow.push((sub, next));
                        }
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    if inline_len < inline.len() {
                        inline[inline_len] = (&inline_frag.selection_set, depth);
                        inline_len += 1;
                    } else {
                        overflow.push((&inline_frag.selection_set, depth));
                    }
                }
                ast::Selection::FragmentSpread(_) => return None,
            }
        }
    }
    Some(max_depth)
}

/// Measure the maximum selection depth of a single selected `operation` against
/// `fragments`.
///
/// Fast paths avoid all heap allocations when the operation uses no fragments
/// or only spreads leaf fragments (fragments that do not spread other
/// fragments). General fragment graphs (including cycles and deep chains) are
/// solved iteratively in O(V + E) time over only the reachable fragments.
pub(crate) fn measure_operation_depth<'d, S: BuildHasher>(
    operation: &'d ast::OperationDefinition,
    fragments: &HashMap<String, &'d ast::FragmentDefinition, S>,
) -> usize {
    if fragments.is_empty() {
        return measure_selection_set_plain(&operation.selection_set, false);
    }

    // Walk `operation.selection_set` iteratively, collecting direct spreads
    // into a small inline buffer first (zero heap allocations for <= 8 spreads).
    let mut own_depth = 0usize;
    let mut inline_walk = [(&operation.selection_set, 0usize); 16];
    let mut inline_walk_len = 1usize;
    let mut overflow_walk: Vec<(&ast::SelectionSet, usize)> = Vec::new();

    let mut inline_spreads: [(&str, usize); 8] = [("", 0); 8];
    let mut inline_spreads_len = 0usize;
    let mut overflow_spreads: Vec<(&str, usize)> = Vec::new();

    while let Some((ss, depth)) = if let Some(top) = overflow_walk.pop() {
        Some(top)
    } else if inline_walk_len > 0 {
        inline_walk_len -= 1;
        Some(inline_walk[inline_walk_len])
    } else {
        None
    } {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    let next = depth.saturating_add(1);
                    if next > own_depth {
                        own_depth = next;
                    }
                    if let Some(sub) = &field.selection_set {
                        if inline_walk_len < inline_walk.len() {
                            inline_walk[inline_walk_len] = (sub, next);
                            inline_walk_len += 1;
                        } else {
                            overflow_walk.push((sub, next));
                        }
                    }
                }
                ast::Selection::InlineFragment(inline_frag) => {
                    if inline_walk_len < inline_walk.len() {
                        inline_walk[inline_walk_len] = (&inline_frag.selection_set, depth);
                        inline_walk_len += 1;
                    } else {
                        overflow_walk.push((&inline_frag.selection_set, depth));
                    }
                }
                ast::Selection::FragmentSpread(spread) => {
                    let name = spread.fragment_name.as_str();
                    if fragments.contains_key(name) {
                        if inline_spreads_len < inline_spreads.len() {
                            inline_spreads[inline_spreads_len] = (name, depth);
                            inline_spreads_len += 1;
                        } else {
                            overflow_spreads.push((name, depth));
                        }
                    }
                }
            }
        }
    }

    if inline_spreads_len == 0 {
        return own_depth;
    }

    // Fast path: if every directly spread fragment is a leaf fragment (contains
    // no nested spreads), compute the exact depth with zero graph allocations.
    let mut fast_max = own_depth;
    let mut all_leaf = true;
    for &(name, rel_depth) in inline_spreads[..inline_spreads_len]
        .iter()
        .chain(overflow_spreads.iter())
    {
        if let Some(&frag) = fragments.get(name) {
            if let Some(frag_depth) = measure_leaf_fragment(&frag.selection_set) {
                fast_max = fast_max.max(rel_depth.saturating_add(frag_depth));
            } else {
                all_leaf = false;
                break;
            }
        }
    }
    if all_leaf {
        return fast_max;
    }

    // General path: discover only the fragments reachable from `operation`,
    // build their weighted spread graph iteratively, and solve SCCs iteratively.
    measure_operation_depth_graph(
        own_depth,
        &inline_spreads[..inline_spreads_len],
        &overflow_spreads,
        fragments,
    )
}

fn measure_operation_depth_graph<'d, S: BuildHasher>(
    own_depth: usize,
    inline_spreads: &[(&str, usize)],
    overflow_spreads: &[(&str, usize)],
    fragments: &HashMap<String, &'d ast::FragmentDefinition, S>,
) -> usize {
    let mut by_name: HashMap<&'d str, usize> = HashMap::new();
    let mut defs: Vec<&'d ast::FragmentDefinition> = Vec::new();
    let mut op_edges: Vec<(usize, usize)> =
        Vec::with_capacity(inline_spreads.len() + overflow_spreads.len());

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

    for &(name, rel_depth) in inline_spreads.iter().chain(overflow_spreads.iter()) {
        if let Some(id) = intern(name, &mut by_name, &mut defs) {
            op_edges.push((id, rel_depth));
        }
    }

    // Expand reachable fragments BFS-style as `defs` grows.
    let mut frag_nodes: Vec<(usize, Vec<(usize, usize)>)> = Vec::new();
    let mut walk_stack: Vec<(&ast::SelectionSet, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < defs.len() {
        let frag = defs[idx];
        let mut frag_own = 0usize;
        let mut edges: Vec<(usize, usize)> = Vec::new();
        walk_stack.clear();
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
}
