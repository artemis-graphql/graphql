//! Field selection validation rules (GraphQL spec Section 5.3):
//! - 5.3.1 Field Selections (`FieldsOnCorrectType`)
//! - 5.3.2 Field Selection Merging (`OverlappingFieldsCanBeMerged`)
//! - 5.3.3 Leaf Field Selections (`ScalarLeafs`)

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use artemis_parser as ast;

use crate::map::OrderedMap;
use crate::types::{FieldDef, Schema, TypeDef, TypeRef};
use crate::validation::ValidationContext;

pub(crate) fn check(ctx: &mut ValidationContext<'_>) {
    fields_on_correct_type_and_scalar_leafs(ctx);
    overlapping_fields_can_be_merged(ctx);
}

/// 5.3.1 `FieldsOnCorrectType` + 5.3.3 `ScalarLeafs`
fn fields_on_correct_type_and_scalar_leafs(ctx: &mut ValidationContext<'_>) {
    let mut errors = Vec::new();
    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                if let Some(root) = ctx.schema.root_type(op.operation_type) {
                    walk_fields(
                        ctx.schema,
                        Some(root.name.as_str()),
                        &op.selection_set,
                        &mut errors,
                    );
                } else {
                    errors.push((
                        format!(
                            "Schema is not configured for {} operations.",
                            op.operation_type.as_str()
                        ),
                        op.span,
                    ));
                }
            }
            ast::Definition::Fragment(frag) => {
                let tc = frag.type_condition.as_str();
                let parent = ctx
                    .schema
                    .get_type(tc)
                    .filter(|t| t.is_composite_type())
                    .map(TypeDef::name);
                walk_fields(ctx.schema, parent, &frag.selection_set, &mut errors);
            }
            _ => {}
        }
    }
    for (msg, span) in errors {
        ctx.report(msg, span);
    }
}

fn walk_fields(
    schema: &Schema,
    parent_type: Option<&str>,
    ss: &ast::SelectionSet,
    errors: &mut Vec<(String, ast::Span)>,
) {
    for sel in &ss.selections {
        match sel {
            ast::Selection::Field(field) => {
                let mut child_parent: Option<&str> = None;
                if let Some(parent_name) = parent_type {
                    if let Some(fdef) =
                        schema.get_field_def_borrowed(parent_name, field.name.as_str())
                    {
                        let named = fdef.ty.named_type();
                        if let Some(target_ty) = schema.get_type(named) {
                            if target_ty.is_leaf_type() {
                                if let Some(sub) = &field.selection_set {
                                    errors.push((
                                        format!(
                                            "Field \"{}\" must not have a selection since type \"{}\" has no subfields.",
                                            field.name.as_str(),
                                            fdef.ty
                                        ),
                                        sub.span,
                                    ));
                                }
                            } else {
                                if field.selection_set.is_none() {
                                    errors.push((
                                        format!(
                                            "Field \"{}\" of type \"{}\" must have a selection of subfields.",
                                            field.name.as_str(),
                                            fdef.ty
                                        ),
                                        field.span,
                                    ));
                                }
                                child_parent = Some(target_ty.name());
                            }
                        }
                    } else {
                        errors.push((
                            format!(
                                "Cannot query field \"{}\" on type \"{parent_name}\".",
                                field.name.as_str()
                            ),
                            field.span,
                        ));
                    }
                }
                if let Some(sub) = &field.selection_set {
                    walk_fields(schema, child_parent, sub, errors);
                }
            }
            ast::Selection::InlineFragment(inline) => {
                let next_parent = match &inline.type_condition {
                    Some(tc) => schema
                        .get_type(tc.as_str())
                        .filter(|t| t.is_composite_type())
                        .map(TypeDef::name),
                    None => parent_type,
                };
                walk_fields(schema, next_parent, &inline.selection_set, errors);
            }
            ast::Selection::FragmentSpread(_) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 5.3.2 OverlappingFieldsCanBeMerged (FieldsInSetCanMerge)
// ---------------------------------------------------------------------------

/// Response-name -> fields map, insertion-ordered so conflicts are reported deterministically.
type FieldMap<'a> = OrderedMap<&'a str, FieldEntries<'a>>;

#[derive(Clone)]
enum FieldEntries<'a> {
    One(FieldEntry<'a>),
    Many(Vec<FieldEntry<'a>>),
}

impl<'a> FieldEntries<'a> {
    #[inline]
    fn as_slice(&self) -> &[FieldEntry<'a>] {
        match self {
            Self::One(e) => std::slice::from_ref(e),
            Self::Many(v) => v.as_slice(),
        }
    }

    #[inline]
    fn push(&mut self, entry: FieldEntry<'a>) {
        match self {
            Self::One(first) => {
                *self = Self::Many(vec![*first, entry]);
            }
            Self::Many(v) => v.push(entry),
        }
    }
}

#[derive(Clone, Copy)]
struct FieldEntry<'a> {
    parent_type: Option<&'a str>,
    field: &'a ast::Field,
    field_def: Option<&'a FieldDef>,
}

/// Explicit comparison state for a canonical pair `(frag_a, frag_b)` in
/// [`MergeValidator`]. `Always` (non-mutually-exclusive) subsumes
/// `MutuallyExclusiveOnly`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairComparisonState {
    MutuallyExclusiveOnly,
    Always,
}

type CachedFragmentFields<'a> = Rc<(FieldMap<'a>, Vec<&'a str>)>;

struct MergeValidator<'a> {
    schema: &'a Schema,
    fragments: &'a HashMap<&'a str, &'a ast::FragmentDefinition>,
    compared_fragment_pairs: HashMap<(&'a str, &'a str), PairComparisonState>,
    fragment_fields_cache: HashMap<&'a str, CachedFragmentFields<'a>>,
    errors: Vec<(String, ast::Span)>,
}

fn overlapping_fields_can_be_merged(ctx: &mut ValidationContext<'_>) {
    let mut validator = MergeValidator {
        schema: ctx.schema,
        fragments: &ctx.fragments,
        compared_fragment_pairs: HashMap::new(),
        fragment_fields_cache: HashMap::new(),
        errors: Vec::new(),
    };

    for def in &ctx.document.definitions {
        match def {
            ast::Definition::Operation(op) => {
                let parent = ctx
                    .schema
                    .root_type(op.operation_type)
                    .map(|o| o.name.as_str());
                validator.check_selection_set_recursive(parent, &op.selection_set);
            }
            ast::Definition::Fragment(frag) => {
                let tc = frag.type_condition.as_str();
                let parent = ctx
                    .schema
                    .get_type(tc)
                    .filter(|t| t.is_composite_type())
                    .map(TypeDef::name);
                validator.check_selection_set_recursive(parent, &frag.selection_set);
            }
            _ => {}
        }
    }

    for (msg, span) in validator.errors {
        ctx.report(msg, span);
    }
}

impl<'a> MergeValidator<'a> {
    fn check_selection_set_recursive(
        &mut self,
        parent_type: Option<&'a str>,
        ss: &'a ast::SelectionSet,
    ) {
        let conflicts = self.find_conflicts_within_selection_set(parent_type, ss);
        for conflict in conflicts {
            self.errors.push((conflict.reason, conflict.span));
        }

        // Recurse into direct child field selection sets (walking through inline
        // fragments without re-running `find_conflicts_within_selection_set` on
        // the inline fragment itself, since `collect_fields_rec` already flattened
        // it into the enclosing selection set).
        self.check_child_selection_sets(parent_type, ss);
    }

    fn check_child_selection_sets(
        &mut self,
        parent_type: Option<&'a str>,
        ss: &'a ast::SelectionSet,
    ) {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(f) => {
                    if let Some(sub) = &f.selection_set {
                        let next_parent = parent_type
                            .and_then(|p| self.schema.get_field_def_borrowed(p, f.name.as_str()))
                            .and_then(|fd| self.schema.get_type(fd.ty.named_type()))
                            .filter(|t| t.is_composite_type())
                            .map(TypeDef::name);
                        self.check_selection_set_recursive(next_parent, sub);
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    let next_parent = match &inline.type_condition {
                        Some(tc) => self
                            .schema
                            .get_type(tc.as_str())
                            .filter(|t| t.is_composite_type())
                            .map(TypeDef::name),
                        None => parent_type,
                    };
                    self.check_child_selection_sets(next_parent, &inline.selection_set);
                }
                ast::Selection::FragmentSpread(_) => {}
            }
        }
    }

    fn get_fragment_fields_and_names(
        &mut self,
        frag: &'a ast::FragmentDefinition,
    ) -> CachedFragmentFields<'a> {
        let fname = frag.name.as_str();
        if let Some(cached) = self.fragment_fields_cache.get(fname) {
            return Rc::clone(cached);
        }
        let parent = self
            .schema
            .get_type(frag.type_condition.as_str())
            .filter(|t| t.is_composite_type())
            .map(TypeDef::name);
        let collected =
            Rc::new(self.collect_fields_and_fragment_names(parent, &frag.selection_set));
        self.fragment_fields_cache
            .insert(fname, Rc::clone(&collected));
        collected
    }

    fn collect_fields_and_fragment_names(
        &self,
        parent_type: Option<&'a str>,
        ss: &'a ast::SelectionSet,
    ) -> (FieldMap<'a>, Vec<&'a str>) {
        let mut fields: FieldMap<'a> = OrderedMap::with_capacity(ss.selections.len());
        let mut frag_names: Vec<&'a str> = Vec::new();
        self.collect_fields_rec(parent_type, ss, &mut fields, &mut frag_names);
        (fields, frag_names)
    }

    fn collect_fields_rec(
        &self,
        parent_type: Option<&'a str>,
        ss: &'a ast::SelectionSet,
        fields: &mut FieldMap<'a>,
        frag_names: &mut Vec<&'a str>,
    ) {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(field) => {
                    let response_name = field
                        .alias
                        .as_ref()
                        .map_or_else(|| field.name.as_str(), ast::Name::as_str);
                    let field_def = parent_type
                        .and_then(|p| self.schema.get_field_def_borrowed(p, field.name.as_str()));
                    let entry = FieldEntry {
                        parent_type,
                        field,
                        field_def,
                    };
                    if let Some(list) = fields.get_mut(response_name) {
                        list.push(entry);
                    } else {
                        fields.push_unique(response_name, FieldEntries::One(entry));
                    }
                }
                ast::Selection::InlineFragment(inline) => {
                    let next_parent = match &inline.type_condition {
                        Some(tc) => self
                            .schema
                            .get_type(tc.as_str())
                            .filter(|t| t.is_composite_type())
                            .map(TypeDef::name),
                        None => parent_type,
                    };
                    self.collect_fields_rec(next_parent, &inline.selection_set, fields, frag_names);
                }
                ast::Selection::FragmentSpread(spread) => {
                    let fname = spread.fragment_name.as_str();
                    if !frag_names.contains(&fname) {
                        frag_names.push(fname);
                    }
                }
            }
        }
    }

    fn collect_direct_fragment_names(ss: &'a ast::SelectionSet, out: &mut Vec<&'a str>) {
        for sel in &ss.selections {
            match sel {
                ast::Selection::Field(_) => {}
                ast::Selection::InlineFragment(inline) => {
                    Self::collect_direct_fragment_names(&inline.selection_set, out);
                }
                ast::Selection::FragmentSpread(spread) => {
                    out.push(spread.fragment_name.as_str());
                }
            }
        }
    }

    fn collect_all_referenced_fragments(
        &self,
        initial: &[&'a str],
    ) -> Vec<&'a ast::FragmentDefinition> {
        if initial.is_empty() {
            return Vec::new();
        }
        let mut visited: HashSet<&'a str> = HashSet::with_capacity(initial.len());
        let mut queue: Vec<&'a str> = initial.to_vec();
        let mut out = Vec::with_capacity(initial.len());
        while let Some(name) = queue.pop() {
            if visited.insert(name)
                && let Some(&frag) = self.fragments.get(name)
            {
                out.push(frag);
                Self::collect_direct_fragment_names(&frag.selection_set, &mut queue);
            }
        }
        out
    }

    fn find_conflicts_within_selection_set(
        &mut self,
        parent_type: Option<&'a str>,
        ss: &'a ast::SelectionSet,
    ) -> Vec<Conflict> {
        let mut conflicts = Vec::new();
        let (field_map, direct_frags) = self.collect_fields_and_fragment_names(parent_type, ss);

        // (A) Conflicts among direct fields within this selection set.
        self.collect_conflicts_within_map(&field_map, &mut conflicts);

        if direct_frags.is_empty() {
            return conflicts;
        }

        // Expand referenced fragments for comparisons.
        let frags = self.collect_all_referenced_fragments(&direct_frags);

        for (i, frag_a) in frags.iter().enumerate() {
            let cached_a = self.get_fragment_fields_and_names(frag_a);

            // (B) Conflicts between direct fields and fragment A.
            self.collect_conflicts_between_maps(false, &field_map, &cached_a.0, &mut conflicts);

            // (C) Conflicts between fragment A and fragment B.
            for frag_b in &frags[(i + 1)..] {
                self.find_conflicts_between_fragments(
                    false,
                    frag_a.name.as_str(),
                    frag_b.name.as_str(),
                    &mut conflicts,
                );
            }
        }

        conflicts
    }

    fn find_conflicts_between_fragments(
        &mut self,
        parent_fields_are_mutually_exclusive: bool,
        frag_name_a: &'a str,
        frag_name_b: &'a str,
        conflicts: &mut Vec<Conflict>,
    ) {
        if frag_name_a == frag_name_b {
            return;
        }
        let key = if frag_name_a <= frag_name_b {
            (frag_name_a, frag_name_b)
        } else {
            (frag_name_b, frag_name_a)
        };
        let requested = if parent_fields_are_mutually_exclusive {
            PairComparisonState::MutuallyExclusiveOnly
        } else {
            PairComparisonState::Always
        };
        match (self.compared_fragment_pairs.get(&key).copied(), requested) {
            // `Always` already covers both `Always` and `MutuallyExclusiveOnly`.
            (Some(PairComparisonState::Always), _)
            | (
                Some(PairComparisonState::MutuallyExclusiveOnly),
                PairComparisonState::MutuallyExclusiveOnly,
            ) => return,
            // First comparison, or upgrading `MutuallyExclusiveOnly` -> `Always`.
            (None, _)
            | (Some(PairComparisonState::MutuallyExclusiveOnly), PairComparisonState::Always) => {
                self.compared_fragment_pairs.insert(key, requested);
            }
        }

        let (Some(&frag_a), Some(&frag_b)) = (
            self.fragments.get(frag_name_a),
            self.fragments.get(frag_name_b),
        ) else {
            return;
        };

        let cached_a = self.get_fragment_fields_and_names(frag_a);
        let cached_b = self.get_fragment_fields_and_names(frag_b);

        self.collect_conflicts_between_maps(
            parent_fields_are_mutually_exclusive,
            &cached_a.0,
            &cached_b.0,
            conflicts,
        );

        for nb in &cached_b.1 {
            self.find_conflicts_between_fragments(
                parent_fields_are_mutually_exclusive,
                frag_name_a,
                nb,
                conflicts,
            );
        }
        for na in &cached_a.1 {
            self.find_conflicts_between_fragments(
                parent_fields_are_mutually_exclusive,
                na,
                frag_name_b,
                conflicts,
            );
        }
    }

    fn collect_conflicts_within_map(
        &mut self,
        field_map: &FieldMap<'a>,
        conflicts: &mut Vec<Conflict>,
    ) {
        for (response_name, entries) in field_map {
            let slice = entries.as_slice();
            if slice.len() < 2 {
                continue;
            }
            for i in 0..slice.len() {
                for j in (i + 1)..slice.len() {
                    self.find_conflicts(false, response_name, &slice[i], &slice[j], conflicts);
                }
            }
        }
    }

    fn collect_conflicts_between_maps(
        &mut self,
        parent_fields_are_mutually_exclusive: bool,
        map_a: &FieldMap<'a>,
        map_b: &FieldMap<'a>,
        conflicts: &mut Vec<Conflict>,
    ) {
        for (response_name, entries_a) in map_a {
            if let Some(entries_b) = map_b.get(response_name) {
                for ea in entries_a.as_slice() {
                    for eb in entries_b.as_slice() {
                        self.find_conflicts(
                            parent_fields_are_mutually_exclusive,
                            response_name,
                            ea,
                            eb,
                            conflicts,
                        );
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn find_conflicts(
        &mut self,
        parent_fields_are_mutually_exclusive: bool,
        response_name: &str,
        a: &FieldEntry<'a>,
        b: &FieldEntry<'a>,
        conflicts: &mut Vec<Conflict>,
    ) {
        let are_mutually_exclusive = parent_fields_are_mutually_exclusive
            || match (a.parent_type, b.parent_type) {
                (Some(pa), Some(pb)) if pa != pb => {
                    matches!(self.schema.get_type(pa), Some(TypeDef::Object(_)))
                        && matches!(self.schema.get_type(pb), Some(TypeDef::Object(_)))
                }
                _ => false,
            };

        if !are_mutually_exclusive {
            if a.field.name.as_str() != b.field.name.as_str() {
                conflicts.push(Conflict {
                    reason: format!(
                        "Fields \"{response_name}\" conflict because \"{}\" and \"{}\" are different fields. Use different aliases on the fields to fetch both if this was intentional.",
                        a.field.name.as_str(),
                        b.field.name.as_str()
                    ),
                    span: a.field.span,
                });
                return;
            }
            if !same_arguments(&a.field.arguments, &b.field.arguments) {
                conflicts.push(Conflict {
                    reason: format!(
                        "Fields \"{response_name}\" conflict because they have differing arguments. Use different aliases on the fields to fetch both if this was intentional."
                    ),
                    span: a.field.span,
                });
                return;
            }
        }

        // Check return type compatibility (`doTypesConflict`).
        if let (Some(def_a), Some(def_b)) = (&a.field_def, &b.field_def)
            && do_types_conflict(self.schema, &def_a.ty, &def_b.ty)
        {
            conflicts.push(Conflict {
                reason: format!(
                    "Fields \"{response_name}\" conflict because they return conflicting types \"{}\" and \"{}\". Use different aliases on the fields to fetch both if this was intentional.",
                    def_a.ty, def_b.ty
                ),
                span: a.field.span,
            });
            return;
        }

        // Recursively check merged sub-selection sets, preserving every
        // sub-conflict so no cached fragment comparison is ever silently dropped.
        if let (Some(sub_a), Some(sub_b)) = (&a.field.selection_set, &b.field.selection_set) {
            let sub_parent_a = a
                .field_def
                .as_ref()
                .and_then(|d| self.schema.get_type(d.ty.named_type()))
                .filter(|t| t.is_composite_type())
                .map(TypeDef::name);
            let sub_parent_b = b
                .field_def
                .as_ref()
                .and_then(|d| self.schema.get_type(d.ty.named_type()))
                .filter(|t| t.is_composite_type())
                .map(TypeDef::name);

            let (sub_map_a, sub_frags_a) =
                self.collect_fields_and_fragment_names(sub_parent_a, sub_a);
            let (sub_map_b, sub_frags_b) =
                self.collect_fields_and_fragment_names(sub_parent_b, sub_b);

            let mut sub_conflicts = Vec::new();
            self.collect_conflicts_between_maps(
                are_mutually_exclusive,
                &sub_map_a,
                &sub_map_b,
                &mut sub_conflicts,
            );

            let all_frags_a = self.collect_all_referenced_fragments(&sub_frags_a);
            let all_frags_b = self.collect_all_referenced_fragments(&sub_frags_b);

            for fb in &all_frags_b {
                let cached_b = self.get_fragment_fields_and_names(fb);
                self.collect_conflicts_between_maps(
                    are_mutually_exclusive,
                    &sub_map_a,
                    &cached_b.0,
                    &mut sub_conflicts,
                );
            }
            for fa in &all_frags_a {
                let cached_a = self.get_fragment_fields_and_names(fa);
                self.collect_conflicts_between_maps(
                    are_mutually_exclusive,
                    &cached_a.0,
                    &sub_map_b,
                    &mut sub_conflicts,
                );
                for fb in &all_frags_b {
                    self.find_conflicts_between_fragments(
                        are_mutually_exclusive,
                        fa.name.as_str(),
                        fb.name.as_str(),
                        &mut sub_conflicts,
                    );
                }
            }

            for sub in sub_conflicts {
                conflicts.push(Conflict {
                    reason: format!(
                        "Fields \"{response_name}\" conflict because subfields conflict: {}",
                        sub.reason
                    ),
                    span: a.field.span,
                });
            }
        }
    }
}

struct Conflict {
    reason: String,
    span: ast::Span,
}

fn do_types_conflict(schema: &Schema, type_a: &TypeRef, type_b: &TypeRef) -> bool {
    match (type_a, type_b) {
        (TypeRef::List(a), TypeRef::List(b)) | (TypeRef::NonNull(a), TypeRef::NonNull(b)) => {
            do_types_conflict(schema, a, b)
        }
        (TypeRef::List(_) | TypeRef::NonNull(_), _)
        | (_, TypeRef::List(_) | TypeRef::NonNull(_)) => true,
        (TypeRef::Named(na), TypeRef::Named(nb)) => {
            if na == nb {
                return false;
            }
            let a_leaf = schema.get_type(na).is_some_and(TypeDef::is_leaf_type);
            let b_leaf = schema.get_type(nb).is_some_and(TypeDef::is_leaf_type);
            a_leaf || b_leaf
        }
    }
}

fn same_arguments(a: &[ast::Argument], b: &[ast::Argument]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().all(|arg_a| {
        b.iter()
            .find(|arg_b| arg_b.name.as_str() == arg_a.name.as_str())
            .is_some_and(|arg_b| same_ast_value(&arg_a.value, &arg_b.value))
    })
}

fn same_ast_value(a: &ast::Value, b: &ast::Value) -> bool {
    match (&a.kind, &b.kind) {
        (ast::ValueKind::Variable(va), ast::ValueKind::Variable(vb)) => va.as_str() == vb.as_str(),
        (ast::ValueKind::Int(ia), ast::ValueKind::Int(ib)) => ia == ib,
        (ast::ValueKind::Float(fa), ast::ValueKind::Float(fb)) => fa == fb,
        (ast::ValueKind::String(sa), ast::ValueKind::String(sb)) => sa.value == sb.value,
        (ast::ValueKind::Boolean(ba), ast::ValueKind::Boolean(bb)) => ba == bb,
        (ast::ValueKind::Null, ast::ValueKind::Null) => true,
        (ast::ValueKind::Enum(ea), ast::ValueKind::Enum(eb)) => ea.as_str() == eb.as_str(),
        (ast::ValueKind::List(la), ast::ValueKind::List(lb)) => {
            la.len() == lb.len()
                && la
                    .iter()
                    .zip(lb.iter())
                    .all(|(xa, xb)| same_ast_value(xa, xb))
        }
        (ast::ValueKind::Object(oa), ast::ValueKind::Object(ob)) => {
            oa.len() == ob.len()
                && oa.iter().all(|fa| {
                    ob.iter()
                        .find(|fb| fb.name.as_str() == fa.name.as_str())
                        .is_some_and(|fb| same_ast_value(&fa.value, &fb.value))
                })
        }
        _ => false,
    }
}
