//! Planning incremental execution: which fields are deferred where.
//!
//! This follows graphql-js 17's execution plan (`collectFields` with
//! `DeferUsage`s, `buildExecutionPlan`):
//!
//! - Field collection tags every collected field node with the deferred
//!   fragment ([`DeferUsage`]) it was found in, if any. Each active `@defer`
//!   creates a new usage whose parent is the usage it was found under.
//!   Sub-selections inherit the tag of the field node they belong to.
//! - A response key's *defer set* is the set of its nodes' tags, reduced to
//!   the outermost usages (a usage nested in another usage of the set is
//!   dropped), and empty if any node is not deferred at all.
//! - Fields whose defer set equals the current execution unit's set execute
//!   now; the others are grouped by defer set into *deferred grouped field
//!   sets*, executed later and delivered with the fragments of their set.
//!   A field that is both deferred and not deferred is executed now and not
//!   repeated (deduplication).
//!
//! On top of that, [`Analysis`] marks the field nodes whose subtree contains
//! an active `@defer` or `@stream`: every other field (with uniformly tagged
//! nodes) is delegated whole to the general executor, so incremental
//! execution only walks the "spine" leading to deferred and streamed work.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use artemis_parser as ast;

use crate::executor::{does_fragment_type_apply, should_include_directives};
use crate::map::OrderedMap;
use crate::types::{ObjectType, Schema};
use crate::value::Value;

/// One deferred fragment usage found by field collection (graphql-js
/// `DeferUsage`). Identity (the `Arc` pointer) is what matters.
#[derive(Debug)]
pub(crate) struct DeferUsage {
    pub(crate) label: Option<String>,
    pub(crate) parent: Option<Usage>,
    /// The `@defer` directive node this usage is of. One directive has
    /// several usages when its fragment is collected more than once.
    directive: DeferKey,
}

/// What a fragment spread is collected under: the address of the `@defer`
/// directive node of the innermost defer usage around it, or [`NOT_DEFERRED`].
type DeferKey = usize;

/// The [`DeferKey`] of a spread outside every `@defer`.
const NOT_DEFERRED: DeferKey = 0;

impl Drop for DeferUsage {
    fn drop(&mut self) {
        // Iteratively unwind parent chains so a deeply nested chain of deferred
        // fragments cannot overflow the stack on drop.
        let mut cur = self.parent.take();
        while let Some(arc) = cur {
            match Arc::try_unwrap(arc) {
                Ok(mut inner) => cur = inner.parent.take(),
                Err(_) => break,
            }
        }
    }
}

/// Shared handle to a [`DeferUsage`], compared by pointer.
pub(crate) type Usage = Arc<DeferUsage>;

/// A collected field node and the deferred fragment it was found in.
#[derive(Clone)]
pub(crate) struct FieldDetail<'a> {
    pub(crate) node: &'a ast::Field,
    pub(crate) tag: Option<Usage>,
}

/// All nodes of one response key.
pub(crate) type FieldGroup<'a> = Vec<FieldDetail<'a>>;

/// Response keys with their nodes, in collection order.
pub(crate) type GroupedFields<'a> = Vec<(&'a str, FieldGroup<'a>)>;

/// A set of defer usages (sorted by pointer, no duplicates).
#[derive(Clone, Default)]
pub(crate) struct DeferSet(Vec<Usage>);

impl DeferSet {
    fn single(usage: Usage) -> Self {
        Self(vec![usage])
    }

    fn insert(&mut self, usage: &Usage) {
        let key = Arc::as_ptr(usage).addr();
        if let Err(pos) = self.0.binary_search_by_key(&key, |u| Arc::as_ptr(u).addr()) {
            self.0.insert(pos, Arc::clone(usage));
        }
    }

    fn contains(&self, usage: &Usage) -> bool {
        let key = Arc::as_ptr(usage).addr();
        self.0
            .binary_search_by_key(&key, |u| Arc::as_ptr(u).addr())
            .is_ok()
    }

    fn same(&self, other: &Self) -> bool {
        self.0.len() == other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| Arc::ptr_eq(a, b))
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Usage> {
        self.0.iter()
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[Usage] {
        self.0.as_slice()
    }
}

/// Maps the defer usages in scope to the deferred fragment records created
/// for them along the current response path.
#[derive(Clone, Default)]
pub(crate) struct DeferMap(Vec<(Usage, usize)>);

impl DeferMap {
    pub(crate) fn get(&self, usage: &Usage) -> Option<usize> {
        self.0
            .iter()
            .rev()
            .find(|(u, _)| Arc::ptr_eq(u, usage))
            .map(|(_, key)| *key)
    }

    pub(crate) fn insert(&mut self, usage: Usage, key: usize) {
        self.0.push((usage, key));
    }
}

/// `getFilteredDeferUsageSet`: the defer set of one response key.
fn filtered_defer_set(group: &FieldGroup<'_>, general: bool) -> DeferSet {
    if !general && let [only] = group.as_slice() {
        return match &only.tag {
            None => DeferSet::default(),
            Some(usage) => DeferSet::single(Arc::clone(usage)),
        };
    }
    let mut set = DeferSet::default();
    for detail in group {
        match &detail.tag {
            None => return DeferSet::default(),
            Some(usage) => set.insert(usage),
        }
    }
    if !general && set.0.len() <= 1 {
        return set;
    }
    let mut keep = DeferSet::default();
    'outer: for usage in set.iter() {
        let mut parent = usage.parent.as_ref();
        while let Some(p) = parent {
            if set.contains(p) {
                continue 'outer;
            }
            parent = p.parent.as_ref();
        }
        keep.insert(usage);
    }
    keep
}

/// `buildExecutionPlan`: the fields to execute now and the deferred grouped
/// field sets, keyed by defer set (in first-seen order).
pub(crate) struct ExecutionPlan<'a> {
    pub(crate) current: GroupedFields<'a>,
    pub(crate) deferred: Vec<(DeferSet, GroupedFields<'a>)>,
}

pub(crate) fn build_plan<'a>(
    grouped: GroupedFields<'a>,
    current_set: &DeferSet,
    general: bool,
) -> ExecutionPlan<'a> {
    let mut current = Vec::with_capacity(grouped.len());
    let mut deferred: Vec<(DeferSet, GroupedFields<'a>)> = Vec::new();
    for (key, group) in grouped {
        let set = filtered_defer_set(&group, general);
        if set.same(current_set) {
            current.push((key, group));
            continue;
        }
        if let Some((_, fields)) = deferred.iter_mut().find(|(s, _)| s.same(&set)) {
            fields.push((key, group));
        } else {
            deferred.push((set, vec![(key, group)]));
        }
    }
    ExecutionPlan { current, deferred }
}

/// `true` if the operation being executed is a subscription (where `@defer`
/// and `@stream` are never active: the proposal disallows them there).
fn incremental_allowed(operation: &ast::OperationDefinition) -> bool {
    operation.operation_type != ast::OperationType::Subscription
}

/// The value of a directive's `if: Boolean! = true` argument.
pub(crate) fn directive_if(
    directive: &ast::Directive,
    variables: &OrderedMap<String, Value>,
) -> bool {
    match directive.arguments.iter().find(|a| a.name.as_str() == "if") {
        None => true,
        Some(arg) => match &arg.value.kind {
            ast::ValueKind::Boolean(b) => *b,
            ast::ValueKind::Variable(v) => variables
                .get(v.as_str())
                .and_then(Value::as_bool)
                .unwrap_or(true),
            _ => true,
        },
    }
}

/// A directive's `label: String` argument.
pub(crate) fn directive_label(
    directive: &ast::Directive,
    variables: &OrderedMap<String, Value>,
) -> Option<String> {
    let arg = directive
        .arguments
        .iter()
        .find(|a| a.name.as_str() == "label")?;
    match &arg.value.kind {
        ast::ValueKind::String(s) => Some(s.value.as_str().to_owned()),
        ast::ValueKind::Variable(v) => variables
            .get(v.as_str())
            .and_then(Value::as_str)
            .map(str::to_owned),
        _ => None,
    }
}

/// The active `@defer` directive of a fragment, if any.
fn active_defer<'d>(
    directives: &'d [ast::Directive],
    variables: &OrderedMap<String, Value>,
) -> Option<&'d ast::Directive> {
    directives
        .iter()
        .find(|d| d.name.as_str() == "defer")
        .filter(|d| directive_if(d, variables))
}

/// The active `@stream` directive of a field, if any.
pub(crate) fn active_stream<'d>(
    field: &'d ast::Field,
    variables: &OrderedMap<String, Value>,
) -> Option<&'d ast::Directive> {
    field
        .directives
        .iter()
        .find(|d| d.name.as_str() == "stream")
        .filter(|d| directive_if(d, variables))
}

/// Field nodes whose selection set contains an active `@defer` or `@stream`.
pub(crate) struct Analysis {
    /// Addresses of field nodes (in the document the analysis ran on) whose
    /// subtree contains an active directive.
    subtree_active: HashSet<usize>,
    /// `true` if the operation has any active `@defer` or `@stream`.
    pub(crate) active: bool,
}

fn addr(field: &ast::Field) -> usize {
    std::ptr::from_ref(field).addr()
}

impl Analysis {
    /// Analyse `operation` (with its `fragments` and coerced `variables`).
    pub(crate) fn of<S: std::hash::BuildHasher>(
        operation: &ast::OperationDefinition,
        fragments: &HashMap<String, &ast::FragmentDefinition, S>,
        variables: &OrderedMap<String, Value>,
    ) -> Self {
        let mut analysis = Self {
            subtree_active: HashSet::new(),
            active: false,
        };
        if incremental_allowed(operation) {
            analysis.active = analyse_iter(
                &operation.selection_set,
                fragments,
                variables,
                &mut analysis.subtree_active,
            );
        }
        analysis
    }

    /// `true` if the field node's selection set contains an active directive.
    pub(crate) fn subtree_active(&self, field: &ast::Field) -> bool {
        !self.subtree_active.is_empty() && self.subtree_active.contains(&addr(field))
    }
}

#[derive(Clone, Copy)]
enum AnalysisOwner<'d> {
    Root,
    Inline,
    Field(&'d ast::Field, bool),
    Fragment(&'d str),
}

#[derive(Clone, Copy)]
struct AnalysisFrame<'d> {
    sels: &'d [ast::Selection],
    idx: usize,
    any: bool,
    owner: AnalysisOwner<'d>,
}

/// Strictly iterative post-order traversal equivalent to the recursive
/// `AnalysisWalker`: marks every field whose subtree contains an active
/// `@defer` or `@stream`, memoising fragments (and breaking cycles with `false`).
fn analyse_iter<'d, S: std::hash::BuildHasher>(
    root: &'d ast::SelectionSet,
    fragments: &HashMap<String, &'d ast::FragmentDefinition, S>,
    variables: &OrderedMap<String, Value>,
    out: &mut HashSet<usize>,
) -> bool {
    let mut memo: HashMap<&'d str, bool> = HashMap::new();
    let empty_frame = AnalysisFrame {
        sels: &[],
        idx: 0,
        any: false,
        owner: AnalysisOwner::Inline,
    };
    let mut stack = crate::depth::InlineStack::<AnalysisFrame<'d>, 16>::new(empty_frame);
    stack.push(AnalysisFrame {
        sels: &root.selections,
        idx: 0,
        any: false,
        owner: AnalysisOwner::Root,
    });

    while let Some(top) = stack.last_mut() {
        if let Some(sel) = top.sels.get(top.idx) {
            top.idx += 1;
            match sel {
                ast::Selection::Field(field) => {
                    let stream = active_stream(field, variables).is_some();
                    if let Some(sub) = &field.selection_set {
                        stack.push(AnalysisFrame {
                            sels: &sub.selections,
                            idx: 0,
                            any: false,
                            owner: AnalysisOwner::Field(field, stream),
                        });
                    } else {
                        top.any |= stream;
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    top.any |= active_defer(&inline.directives, variables).is_some();
                    stack.push(AnalysisFrame {
                        sels: &inline.selection_set.selections,
                        idx: 0,
                        any: false,
                        owner: AnalysisOwner::Inline,
                    });
                }
                ast::Selection::FragmentSpread(spread) => {
                    top.any |= active_defer(&spread.directives, variables).is_some();
                    let name = spread.name.as_str();
                    if let Some(&known) = memo.get(name) {
                        top.any |= known;
                    } else if let Some(&frag) = fragments.get(name) {
                        let fname = frag.name.as_str();
                        memo.insert(fname, false);
                        stack.push(AnalysisFrame {
                            sels: &frag.selection_set.selections,
                            idx: 0,
                            any: false,
                            owner: AnalysisOwner::Fragment(fname),
                        });
                    }
                }
            }
        } else {
            let finished = stack.pop().expect("checked last_mut");
            let child_active = match finished.owner {
                AnalysisOwner::Root => return finished.any,
                AnalysisOwner::Inline => finished.any,
                AnalysisOwner::Field(field, stream) => {
                    if finished.any {
                        out.insert(addr(field));
                    }
                    finished.any | stream
                }
                AnalysisOwner::Fragment(name) => {
                    memo.insert(name, finished.any);
                    finished.any
                }
            };
            if let Some(parent) = stack.last_mut() {
                parent.any |= child_active;
            }
        }
    }
    false
}

/// What field collection needs from the execution.
pub(crate) struct CollectEnv<'e, 'a> {
    pub(crate) schema: &'a Schema,
    pub(crate) source: Option<&'a str>,
    pub(crate) fragments: &'e HashMap<String, &'a ast::FragmentDefinition>,
    pub(crate) variables: &'a OrderedMap<String, Value>,
    pub(crate) operation: &'a ast::OperationDefinition,
    /// No collection shortcuts (test support: the general path).
    pub(crate) general: bool,
}

/// Collected fields of one object plus the defer usages first found there.
pub(crate) struct Collected<'a> {
    pub(crate) fields: GroupedFields<'a>,
    pub(crate) new_usages: Vec<Usage>,
}

/// graphql-js `collectFields` / `collectSubfields` with defer usages: collect
/// `inputs` (selection sets, each with the tag of the node it belongs to) for
/// the concrete `object_type`.
pub(crate) fn collect_tagged<'a>(
    env: &CollectEnv<'_, 'a>,
    object_type: &ObjectType,
    inputs: &[(&'a ast::SelectionSet, Option<Usage>)],
) -> Collected<'a> {
    let est = inputs.first().map_or(0, |(ss, _)| ss.selections.len());
    let mut out = Collector {
        fields: Vec::with_capacity(est),
        index: env.general.then(HashMap::new),
        new_usages: Vec::new(),
        visited: if env.general {
            VisitedFrags::Many(HashSet::new())
        } else {
            VisitedFrags::Empty
        },
    };
    for (ss, tag) in inputs {
        out.collect(env, object_type, ss, tag.as_ref());
    }
    Collected {
        fields: out.fields,
        new_usages: out.new_usages,
    }
}

/// The proposal's visited fragment state: for each fragment, the `@defer`
/// directives it was collected under ([`NOT_DEFERRED`] for none).
enum VisitedFrags<'a> {
    Empty,
    One((&'a str, DeferKey)),
    Many(HashSet<(&'a str, DeferKey)>),
}

impl<'a> VisitedFrags<'a> {
    fn contains(&self, visit: (&'a str, DeferKey)) -> bool {
        match self {
            Self::Empty => false,
            Self::One(first) => *first == visit,
            Self::Many(set) => set.contains(&visit),
        }
    }

    /// Record a spread of the fragment `name` under `key`, and say whether
    /// to collect it. It is skipped when the fragment was already collected
    /// outside every `@defer`, which brought all its fields, or under the
    /// same `@defer` directive. A fragment collected only under a `@defer`
    /// is collected again by a spread outside one: its fields are then not
    /// deferred.
    #[inline]
    fn visit(&mut self, name: &'a str, key: DeferKey) -> bool {
        if self.contains((name, NOT_DEFERRED)) || self.contains((name, key)) {
            return false;
        }
        match self {
            Self::Empty => *self = Self::One((name, key)),
            Self::One(first) => {
                let mut set = HashSet::with_capacity(4);
                set.insert(*first);
                set.insert((name, key));
                *self = Self::Many(set);
            }
            Self::Many(set) => {
                set.insert((name, key));
            }
        }
        true
    }
}

struct CollectFrame<'a> {
    sels: &'a [ast::Selection],
    idx: usize,
    tag: Option<Usage>,
    pushed_frag: bool,
}

struct Collector<'a> {
    fields: GroupedFields<'a>,
    index: Option<HashMap<&'a str, usize>>,
    new_usages: Vec<Usage>,
    visited: VisitedFrags<'a>,
}

impl<'a> Collector<'a> {
    /// The `@defer` among `directives` that makes a new defer usage, if any.
    fn defer_of<'d>(
        env: &CollectEnv<'_, 'a>,
        directives: &'d [ast::Directive],
    ) -> Option<&'d ast::Directive> {
        if !incremental_allowed(env.operation) {
            return None;
        }
        active_defer(directives, env.variables)
    }

    /// A new usage of the `@defer` `directive`, found under `tag`.
    fn new_usage(
        &mut self,
        env: &CollectEnv<'_, 'a>,
        directive: &ast::Directive,
        tag: Option<&Usage>,
    ) -> Usage {
        let usage = Arc::new(DeferUsage {
            label: directive_label(directive, env.variables),
            parent: tag.cloned(),
            directive: std::ptr::from_ref(directive).addr(),
        });
        self.new_usages.push(Arc::clone(&usage));
        usage
    }

    #[allow(clippy::too_many_lines)]
    fn collect(
        &mut self,
        env: &CollectEnv<'_, 'a>,
        object_type: &ObjectType,
        ss: &'a ast::SelectionSet,
        root_tag: Option<&Usage>,
    ) {
        let mut expanding = crate::depth::InlineStack::<&'a str, 8>::new("");
        let mut inline_stack: [Option<CollectFrame<'a>>; 8] = [const { None }; 8];
        let mut inline_len = 0usize;
        let mut overflow_stack: Vec<CollectFrame<'a>> = Vec::new();
        let mut cur_sels: &'a [ast::Selection] = &ss.selections;
        let mut cur_idx = 0usize;
        let mut cur_tag: Option<Usage> = root_tag.cloned();
        let mut cur_pushed = false;

        loop {
            while cur_idx < cur_sels.len() {
                let sel = &cur_sels[cur_idx];
                cur_idx += 1;
                match sel {
                    ast::Selection::Field(field) => {
                        if !should_include_directives(
                            env.schema,
                            env.variables,
                            env.source,
                            &field.directives,
                        ) {
                            continue;
                        }
                        let key = field
                            .alias
                            .as_ref()
                            .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                        let detail = FieldDetail {
                            node: field,
                            tag: cur_tag.clone(),
                        };
                        let existing = if let Some(map) = self.index.as_ref() {
                            map.get(key).copied()
                        } else {
                            self.fields.iter().position(|(k, _)| *k == key)
                        };
                        if let Some(pos) = existing {
                            self.fields[pos].1.push(detail);
                        } else {
                            let pos = self.fields.len();
                            self.fields.push((key, vec![detail]));
                            if let Some(map) = self.index.as_mut() {
                                map.insert(key, pos);
                            } else if self.fields.len() > 12 {
                                let mut map = HashMap::with_capacity(self.fields.len() * 2);
                                for (i, (k, _)) in self.fields.iter().enumerate() {
                                    map.insert(*k, i);
                                }
                                self.index = Some(map);
                            }
                        }
                    }
                    ast::Selection::InlineFragment(inline) => {
                        if !should_include_directives(
                            env.schema,
                            env.variables,
                            env.source,
                            &inline.directives,
                        ) {
                            continue;
                        }
                        if let Some(tc) = &inline.type_condition
                            && !does_fragment_type_apply(env.schema, object_type, tc.as_str())
                        {
                            continue;
                        }
                        let next_tag = match Self::defer_of(env, &inline.directives) {
                            Some(defer) => Some(self.new_usage(env, defer, cur_tag.as_ref())),
                            None => cur_tag.clone(),
                        };
                        if cur_idx < cur_sels.len() || cur_pushed {
                            let saved = CollectFrame {
                                sels: cur_sels,
                                idx: cur_idx,
                                tag: cur_tag,
                                pushed_frag: cur_pushed,
                            };
                            if inline_len < inline_stack.len() {
                                inline_stack[inline_len] = Some(saved);
                                inline_len += 1;
                            } else {
                                overflow_stack.push(saved);
                            }
                        }
                        cur_sels = &inline.selection_set.selections;
                        cur_idx = 0;
                        cur_tag = next_tag;
                        cur_pushed = false;
                    }
                    ast::Selection::FragmentSpread(spread) => {
                        if !should_include_directives(
                            env.schema,
                            env.variables,
                            env.source,
                            &spread.directives,
                        ) {
                            continue;
                        }
                        let name = spread.name.as_str();
                        let Some(&frag) = env.fragments.get(name) else {
                            continue;
                        };
                        if !does_fragment_type_apply(
                            env.schema,
                            object_type,
                            frag.type_condition.as_str(),
                        ) {
                            continue;
                        }
                        // A fragment may be collected again under another
                        // `@defer`, so a spread of a fragment that is being
                        // expanded here is a cycle (only in a document that was
                        // not validated): skip it. A cycle through a field never
                        // reaches execution (`fragment_cycles`).
                        let fname = frag.name.as_str();
                        if expanding.contains(&fname) {
                            continue;
                        }
                        let defer = Self::defer_of(env, &spread.directives);
                        let key = match (defer, &cur_tag) {
                            (Some(defer), _) => std::ptr::from_ref(defer).addr(),
                            (None, Some(usage)) => usage.directive,
                            (None, None) => NOT_DEFERRED,
                        };
                        if !self.visited.visit(fname, key) {
                            continue;
                        }
                        let next_tag = match defer {
                            Some(defer) => Some(self.new_usage(env, defer, cur_tag.as_ref())),
                            None => cur_tag.clone(),
                        };
                        if cur_idx < cur_sels.len() || cur_pushed {
                            let saved = CollectFrame {
                                sels: cur_sels,
                                idx: cur_idx,
                                tag: cur_tag,
                                pushed_frag: cur_pushed,
                            };
                            if inline_len < inline_stack.len() {
                                inline_stack[inline_len] = Some(saved);
                                inline_len += 1;
                            } else {
                                overflow_stack.push(saved);
                            }
                        }
                        expanding.push(fname);
                        cur_sels = &frag.selection_set.selections;
                        cur_idx = 0;
                        cur_tag = next_tag;
                        cur_pushed = true;
                    }
                }
            }
            if cur_pushed {
                expanding.pop();
            }
            let next_frame = if let Some(frame) = overflow_stack.pop() {
                Some(frame)
            } else if inline_len > 0 {
                inline_len -= 1;
                inline_stack[inline_len].take()
            } else {
                None
            };
            match next_frame {
                Some(frame) => {
                    cur_sels = frame.sels;
                    cur_idx = frame.idx;
                    cur_tag = frame.tag;
                    cur_pushed = frame.pushed_frag;
                }
                None => break,
            }
        }
    }
}
