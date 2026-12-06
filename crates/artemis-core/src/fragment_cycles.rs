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

use crate::error::{ErrorLocation, GraphQLError};

/// A spread from a fragment (or the operation) to `target`.
struct Edge<'d> {
    target: usize,
    /// The spread sits below a field of the spreading selection set.
    through_field: bool,
    spread: &'d ast::FragmentSpread,
}

/// The spreads in `ss` (inline fragments are transparent; fields set
/// `through_field`), in document order.
fn spreads<'d>(ss: &'d ast::SelectionSet, ids: &HashMap<&str, usize>, out: &mut Vec<Edge<'d>>) {
    let mut stack: Vec<(&'d ast::SelectionSet, bool, usize)> = vec![(ss, false, 0)];
    while let Some((set, through_field, at)) = stack.pop() {
        let Some(sel) = set.selections.get(at) else {
            continue;
        };
        stack.push((set, through_field, at + 1));
        match sel {
            ast::Selection::Field(field) => {
                if let Some(sub) = &field.selection_set {
                    stack.push((sub, true, 0));
                }
            }
            ast::Selection::InlineFragment(inline) => {
                stack.push((&inline.selection_set, through_field, 0));
            }
            ast::Selection::FragmentSpread(spread) => {
                if let Some(&target) = ids.get(spread.fragment_name.as_str()) {
                    out.push(Edge {
                        target,
                        through_field,
                        spread,
                    });
                }
            }
        }
    }
}

/// The error for the first fragment cycle that passes through a field among
/// the fragments `operation` reaches, if any.
///
/// `fragments` is the executor's fragment index (the definition each name
/// resolves to); `document` gives a deterministic order.
pub(crate) fn cycle_through_field<S: std::hash::BuildHasher>(
    document: &ast::Document,
    operation: &ast::OperationDefinition,
    fragments: &HashMap<String, &ast::FragmentDefinition, S>,
    source: Option<&str>,
) -> Option<GraphQLError> {
    // A cycle through a field needs a fragment with a spread below a field;
    // most documents have none (one stack, reused: at most one allocation).
    let mut stack: Vec<(&ast::SelectionSet, bool)> = Vec::new();
    let any_below_field = fragments.values().any(|frag| {
        stack.clear();
        stack.push((&frag.selection_set, false));
        while let Some((set, below_field)) = stack.pop() {
            for sel in &set.selections {
                match sel {
                    ast::Selection::Field(field) => {
                        if let Some(sub) = &field.selection_set {
                            stack.push((sub, true));
                        }
                    }
                    ast::Selection::InlineFragment(inline) => {
                        stack.push((&inline.selection_set, below_field));
                    }
                    ast::Selection::FragmentSpread(_) if below_field => return true,
                    ast::Selection::FragmentSpread(_) => {}
                }
            }
        }
        false
    });
    if !any_below_field {
        return None;
    }
    drop(stack);

    // The fragments the executor uses, in document order.
    let mut defs: Vec<&ast::FragmentDefinition> = Vec::with_capacity(fragments.len());
    for def in &document.definitions {
        if let ast::Definition::Fragment(frag) = def
            && fragments
                .get(frag.name.as_str())
                .is_some_and(|f| std::ptr::eq(*f, frag))
        {
            defs.push(frag);
        }
    }
    let ids: HashMap<&str, usize> = defs
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    let n = defs.len();
    let mut edges: Vec<Vec<Edge<'_>>> = Vec::with_capacity(n);
    for def in &defs {
        let mut out = Vec::new();
        spreads(&def.selection_set, &ids, &mut out);
        edges.push(out);
    }

    // Fragments reachable from the operation.
    let mut roots = Vec::new();
    spreads(&operation.selection_set, &ids, &mut roots);
    let mut reachable = vec![false; n];
    let mut todo: Vec<usize> = roots.iter().map(|e| e.target).collect();
    while let Some(f) = todo.pop() {
        if !std::mem::replace(&mut reachable[f], true) {
            todo.extend(edges[f].iter().map(|e| e.target));
        }
    }

    let scc = strongly_connected(&edges);
    for (from, out) in edges.iter().enumerate() {
        if !reachable[from] {
            continue;
        }
        for edge in out {
            if edge.through_field && scc[edge.target] == scc[from] {
                return Some(cycle_error(&defs, &edges, edge, from, source));
            }
        }
    }
    None
}

/// `Cannot spread fragment "T" within itself via A, B.`, as validation
/// reports it, for the cycle closed by `edge` (from `from` to its target).
fn cycle_error(
    defs: &[&ast::FragmentDefinition],
    edges: &[Vec<Edge<'_>>],
    edge: &Edge<'_>,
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
        for e in &edges[f] {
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

/// Component index of every node (iterative Kosaraju).
fn strongly_connected(edges: &[Vec<Edge<'_>>]) -> Vec<usize> {
    let n = edges.len();
    // 1. Finish order.
    let mut order = Vec::with_capacity(n);
    let mut visited = vec![false; n];
    for start in 0..n {
        if visited[start] {
            continue;
        }
        visited[start] = true;
        let mut stack = vec![(start, 0usize)];
        while let Some(&mut (node, ref mut next)) = stack.last_mut() {
            if let Some(e) = edges[node].get(*next) {
                *next += 1;
                if !std::mem::replace(&mut visited[e.target], true) {
                    stack.push((e.target, 0));
                }
            } else {
                order.push(node);
                stack.pop();
            }
        }
    }
    // 2. Components on the reversed graph, in reverse finish order.
    let mut reversed: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (from, out) in edges.iter().enumerate() {
        for e in out {
            reversed[e.target].push(from);
        }
    }
    let mut comp = vec![usize::MAX; n];
    let mut count = 0;
    for &start in order.iter().rev() {
        if comp[start] != usize::MAX {
            continue;
        }
        comp[start] = count;
        let mut stack = vec![start];
        while let Some(node) = stack.pop() {
            for &p in &reversed[node] {
                if comp[p] == usize::MAX {
                    comp[p] = count;
                    stack.push(p);
                }
            }
        }
        count += 1;
    }
    comp
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn check(src: &str) -> Option<String> {
        let doc = artemis_parser::parse(src).document;
        let mut op = None;
        let mut frags = HashMap::new();
        for def in &doc.definitions {
            match def {
                ast::Definition::Operation(o) => op = op.or(Some(o)),
                ast::Definition::Fragment(f) => {
                    frags.insert(f.name.as_str().to_owned(), f);
                }
                _ => {}
            }
        }
        cycle_through_field(&doc, op.expect("operation"), &frags, Some(src)).map(|e| {
            let loc = e.locations.first().map(|l| (l.line, l.column));
            format!("{} {loc:?}", e.message)
        })
    }

    #[test]
    fn same_selection_set_cycles_are_not_reported() {
        assert_eq!(check("{ ...F } fragment F on Query { a ...F }"), None);
        assert_eq!(
            check("{ ...F } fragment F on Query { a ...F @defer }"),
            None
        );
        assert_eq!(
            check(
                "{ ...F } fragment F on Query { ... on Query { ...G } } fragment G on Query { ...F @defer }"
            ),
            None
        );
        // Not a cycle: the same fragment at two levels.
        assert_eq!(
            check("{ obj { ...F kid { ...F } } } fragment F on O { a }"),
            None
        );
    }

    #[test]
    fn cycles_through_a_field_are_reported() {
        assert_eq!(
            check("{ obj { ...F } } fragment F on O { a kid { ...F } }").as_deref(),
            Some("Cannot spread fragment \"F\" within itself. Some((1, 44))")
        );
        assert_eq!(
            check("{ obj { ...F } } fragment F on O { ...G } fragment G on O { kid { ... on O { ...F @defer } } }")
                .as_deref(),
            Some("Cannot spread fragment \"F\" within itself via G. Some((1, 78))")
        );
        assert_eq!(
            check("{ ...A } fragment A on Query { obj { ...B } } fragment B on O { kid { ...C } } fragment C on O { ...B }")
                .as_deref(),
            // Reported at the spread below the field (`B`'s `...C`).
            Some("Cannot spread fragment \"C\" within itself via B. Some((1, 71))")
        );
    }

    #[test]
    fn unreachable_cycles_are_not_reported() {
        assert_eq!(check("{ a } fragment F on O { kid { ...F } }"), None);
    }

    #[test]
    fn long_chains_do_not_recurse() {
        let mut src = String::from("{ obj { ...F0 } }");
        for i in 0..20_000 {
            let _ = write!(src, " fragment F{i} on O {{ kid {{ ...F{} }} }}", i + 1);
        }
        src.push_str(" fragment F20000 on O { kid { ...F0 } }");
        let found = check(&src).expect("cycle");
        assert!(found.starts_with("Cannot spread fragment"), "{found}");
    }
}
