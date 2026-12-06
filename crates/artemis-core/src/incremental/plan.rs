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
            let mut walker = AnalysisWalker {
                fragments,
                variables,
                memo: HashMap::new(),
                out: &mut analysis.subtree_active,
            };
            analysis.active = walker.selection_set(&operation.selection_set);
        }
        analysis
    }

    /// `true` if the field node's selection set contains an active directive.
    pub(crate) fn subtree_active(&self, field: &ast::Field) -> bool {
        !self.subtree_active.is_empty() && self.subtree_active.contains(&addr(field))
    }
}

struct AnalysisWalker<'w, 'd, S> {
    fragments: &'w HashMap<String, &'d ast::FragmentDefinition, S>,
    variables: &'w OrderedMap<String, Value>,
    /// Fragment name → whether it contains an active directive (`false`
    /// while it is being walked, which also stops cycles).
    memo: HashMap<&'d str, bool>,
    out: &'w mut HashSet<usize>,
}

impl<'d, S: std::hash::BuildHasher> AnalysisWalker<'_, 'd, S> {
    fn selection_set(&mut self, ss: &'d ast::SelectionSet) -> bool {
        let mut any = false;
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    let mut active = active_stream(field, self.variables).is_some();
                    if let Some(sub) = &field.selection_set
                        && self.selection_set(sub)
                    {
                        self.out.insert(addr(field));
                        active = true;
                    }
                    any |= active;
                }
                ast::Selection::InlineFragment(inline) => {
                    any |= active_defer(&inline.directives, self.variables).is_some();
                    any |= self.selection_set(&inline.selection_set);
                }
                ast::Selection::FragmentSpread(spread) => {
                    any |= active_defer(&spread.directives, self.variables).is_some();
                    let name = spread.fragment_name.as_str();
                    let found = if let Some(&known) = self.memo.get(name) {
                        known
                    } else if let Some(frag) = self.fragments.get(name) {
                        self.memo.insert(frag.name.as_str(), false);
                        let found = self.selection_set(&frag.selection_set);
                        self.memo.insert(frag.name.as_str(), found);
                        found
                    } else {
                        false
                    };
                    any |= found;
                }
            }
        }
        any
    }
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
        out.collect(env, object_type, ss, tag.as_ref(), None);
    }
    Collected {
        fields: out.fields,
        new_usages: out.new_usages,
    }
}

enum VisitedFrags<'a> {
    Empty,
    One(&'a str),
    Many(HashSet<&'a str>),
}

impl<'a> VisitedFrags<'a> {
    #[inline]
    fn insert(&mut self, name: &'a str) -> bool {
        match self {
            Self::Empty => {
                *self = Self::One(name);
                true
            }
            Self::One(first) => {
                if *first == name {
                    false
                } else {
                    let mut set = HashSet::with_capacity(4);
                    set.insert(*first);
                    set.insert(name);
                    *self = Self::Many(set);
                    true
                }
            }
            Self::Many(set) => set.insert(name),
        }
    }
}

/// The fragments being expanded around a selection set, innermost first
/// (a list on the call stack: no allocation).
struct Expanding<'p, 'a> {
    name: &'a str,
    outer: Option<&'p Expanding<'p, 'a>>,
}

impl Expanding<'_, '_> {
    fn contains(&self, name: &str) -> bool {
        let mut at = Some(self);
        while let Some(e) = at {
            if e.name == name {
                return true;
            }
            at = e.outer;
        }
        false
    }
}

struct Collector<'a> {
    fields: GroupedFields<'a>,
    index: Option<HashMap<&'a str, usize>>,
    new_usages: Vec<Usage>,
    visited: VisitedFrags<'a>,
}

impl<'a> Collector<'a> {
    fn new_usage(
        &mut self,
        env: &CollectEnv<'_, 'a>,
        directives: &[ast::Directive],
        tag: Option<&Usage>,
    ) -> Option<Usage> {
        if !incremental_allowed(env.operation) {
            return None;
        }
        let directive = active_defer(directives, env.variables)?;
        let usage = Arc::new(DeferUsage {
            label: directive_label(directive, env.variables),
            parent: tag.cloned(),
        });
        self.new_usages.push(Arc::clone(&usage));
        Some(usage)
    }

    #[allow(clippy::too_many_lines)]
    fn collect(
        &mut self,
        env: &CollectEnv<'_, 'a>,
        object_type: &ObjectType,
        ss: &'a ast::SelectionSet,
        tag: Option<&Usage>,
        expanding: Option<&Expanding<'_, 'a>>,
    ) {
        for sel in &ss.selections {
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
                        tag: tag.cloned(),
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
                    match self.new_usage(env, &inline.directives, tag) {
                        Some(usage) => self.collect(
                            env,
                            object_type,
                            &inline.selection_set,
                            Some(&usage),
                            expanding,
                        ),
                        None => {
                            self.collect(env, object_type, &inline.selection_set, tag, expanding);
                        }
                    }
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
                    let name = spread.fragment_name.as_str();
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
                    // A deferred spread does not consult `visited` (the same
                    // fragment may be collected again under another defer
                    // usage), so a spread of a fragment that is being
                    // expanded here is a cycle (only in a document that was
                    // not validated): skip it, as `visited` skips a plain
                    // spread of it. A cycle through a field never reaches
                    // execution (`fragment_cycles`).
                    if expanding.is_some_and(|e| e.contains(frag.name.as_str())) {
                        continue;
                    }
                    let inner = Expanding {
                        name: frag.name.as_str(),
                        outer: expanding,
                    };
                    if let Some(usage) = self.new_usage(env, &spread.directives, tag) {
                        self.collect(
                            env,
                            object_type,
                            &frag.selection_set,
                            Some(&usage),
                            Some(&inner),
                        );
                    } else {
                        if !self.visited.insert(frag.name.as_str()) {
                            continue;
                        }
                        self.collect(env, object_type, &frag.selection_set, tag, Some(&inner));
                    }
                }
            }
        }
    }
}
