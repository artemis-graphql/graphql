//! From the merged schema and the configuration to a plan of every Rust
//! item to emit: names (with keyword escaping and collision suffixes),
//! Rust types (nullability, lists, boxes that break recursive types),
//! which fields are struct fields and which are resolver methods, entity
//! keys, argument structs and traits.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use artemis_core::Value;
use artemis_parser::{self as ast, OperationType};

use crate::classify::{FieldFacts, FieldRole, classify};
use crate::config::{Config, FieldMode, Layout};
use crate::error::Diagnostic;
use crate::model::{self, Kind, Model, Pos, TypeDef, TypeRef};
use crate::naming::{
    Namer, RenameConflict, TypeName, decide_type_names, pascal_case, rust_field_ident,
    rust_type_ident, snake_case,
};
use crate::paths::{Paths, Rt};
use crate::source::Source;

/// How an input field's default value is emitted in `FromValue`.
#[derive(Debug, Clone)]
pub(crate) enum DefaultExpr {
    /// Direct Rust expression of the field's type, passed to
    /// `artemis_server::input_field_or_else` with zero `Value` round-trip.
    Typed(String),
    /// Fallback GraphQL `Value` decoded through `FromValue` (for custom
    /// scalars or mapped types whose Rust constructor is unknown).
    Value(Value),
}

/// A struct field (or a `oneOf` variant): its GraphQL name, Rust name and
/// type, docs and default.
#[derive(Debug, Clone)]
pub(crate) struct FieldItem {
    pub(crate) key: String,
    pub(crate) rust: String,
    pub(crate) ty: String,
    /// Borrowed return type for `{Type}Ref<'a>` accessors (e.g. `&'a str` or
    /// `Option<&'a str>`) when the field can be read via `input_field_ref`
    /// without allocating.
    pub(crate) ref_ty: Option<String>,
    pub(crate) docs: Vec<String>,
    pub(crate) deprecated: Option<String>,
    pub(crate) default: Option<DefaultExpr>,
}

#[derive(Debug)]
pub(crate) struct ScalarItem {
    pub(crate) rust: String,
    pub(crate) target: String,
    pub(crate) docs: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct EnumValueItem {
    pub(crate) name: String,
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) deprecated: Option<String>,
}

#[derive(Debug)]
pub(crate) struct EnumItem {
    pub(crate) name: String,
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) attrs: Vec<String>,
    pub(crate) values: Vec<EnumValueItem>,
}

/// An input object (struct) or `@oneOf` input object (enum), or an object
/// type's struct.
#[derive(Debug)]
pub(crate) struct StructItem {
    pub(crate) name: String,
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) attrs: Vec<String>,
    pub(crate) fields: Vec<FieldItem>,
    pub(crate) one_of: bool,
    /// `Box<Self>` appears in a recursive type: implement the conversions
    /// for it.
    pub(crate) boxed: bool,
    /// Name of the borrowed parent view `{Type}Ref<'a>` generated alongside
    /// this struct when it has a `{Type}Resolvers` trait.
    pub(crate) parent_ref: Option<String>,
}

#[derive(Debug)]
pub(crate) struct AbstractItem {
    pub(crate) name: String,
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) attrs: Vec<String>,
    /// (GraphQL type, variant, Rust type)
    pub(crate) members: Vec<(String, String, String)>,
    /// `Box<Self>` appears in a recursive type (see [`StructItem::boxed`]).
    pub(crate) boxed: bool,
}

#[derive(Debug)]
pub(crate) enum KeyShape {
    Struct(Vec<FieldItem>),
    /// One variant per resolvable `@key`: (variant, the key's `fields`
    /// selection, its fields).
    Enum(Vec<(String, String, Vec<FieldItem>)>),
}

#[derive(Debug)]
pub(crate) struct KeyItem {
    /// The GraphQL type whose fields the key reads (for error messages).
    pub(crate) type_name: String,
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) derives: Vec<String>,
    pub(crate) shape: KeyShape,
    /// The entity's top-level key (read from a representation), not a
    /// nested selection.
    pub(crate) top_level: bool,
}

#[derive(Debug)]
pub(crate) struct ArgsItem {
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) attrs: Vec<String>,
    pub(crate) fields: Vec<FieldItem>,
}

#[derive(Debug)]
pub(crate) struct Method {
    pub(crate) field: String,
    pub(crate) rust: String,
    pub(crate) docs: Vec<String>,
    pub(crate) deprecated: Option<String>,
    pub(crate) args: Option<String>,
    pub(crate) ret: String,
    pub(crate) is_async: bool,
    /// A field of the subscription root: the method returns the field's
    /// event stream (`EventStream<ret>`) and is registered as a subscribe
    /// resolver.
    pub(crate) subscription: bool,
    /// A subscription field's per-event step (`Config::subscription_event`):
    /// the stream carries these events, mapped by a second method.
    pub(crate) event: Option<EventMethod>,
    /// An async-list resolver (`Config::list_stream`): the method returns
    /// `EventStream<ret>`, `ret` being the list's item type, and is
    /// registered with `list_stream` (or `list_stream_async`).
    pub(crate) stream: bool,
}

/// The per-event method of a subscription field.
#[derive(Debug)]
pub(crate) struct EventMethod {
    /// The method's name (`{field}_event`).
    pub(crate) rust: String,
    /// The Rust type of the source events.
    pub(crate) ty: String,
    pub(crate) is_async: bool,
}

/// How a field-resolver trait receives its parent value.
#[derive(Debug)]
pub(crate) enum ParentParam {
    /// Generated borrowed view `{Type}Ref<'_>` over the parent `Value`.
    Borrowed(String),
    /// Owned type (for `Config::map_type`) decoded via `FromValue`.
    Owned(String),
}

#[derive(Debug)]
pub(crate) enum TraitKind {
    /// Field resolvers; `parent` is `None` for roots.
    Fields {
        parent: Option<ParentParam>,
        methods: Vec<Method>,
    },
    /// The reference resolver of an entity.
    Entity {
        key: String,
        ret: String,
        is_async: bool,
        /// The type has `@external` fields: the method also gets the
        /// representation, which carries the ones `@requires` asks for.
        representation: bool,
    },
}

#[derive(Debug)]
pub(crate) struct TraitItem {
    pub(crate) type_name: String,
    pub(crate) rust: String,
    pub(crate) register_fn: String,
    pub(crate) docs: Vec<String>,
    pub(crate) kind: TraitKind,
}

/// An SDL source as the generated registration embeds it.
#[derive(Debug, Clone)]
pub(crate) enum SdlEmbed {
    /// `include_str!(path)`.
    File { name: String, include: String },
    /// A string literal.
    Text { name: String, text: String },
}

/// Everything to emit.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) paths: Paths,
    pub(crate) layout: Layout,
    pub(crate) derives: Vec<String>,
    pub(crate) enum_derives: Vec<String>,
    pub(crate) scalars: Vec<ScalarItem>,
    pub(crate) enums: Vec<EnumItem>,
    pub(crate) inputs: Vec<StructItem>,
    pub(crate) objects: Vec<StructItem>,
    pub(crate) abstracts: Vec<AbstractItem>,
    pub(crate) keys: Vec<KeyItem>,
    pub(crate) args: Vec<ArgsItem>,
    pub(crate) traits: Vec<TraitItem>,
    pub(crate) coercions: Vec<(String, String, String)>,
    pub(crate) properties: Vec<(String, String)>,
    pub(crate) sdl: Vec<SdlEmbed>,
}

/// Edit distance, for "did you mean" hints.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != *cb);
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// "did you mean `x`?" for the closest candidate within a small distance.
pub(crate) fn did_you_mean<'a>(
    name: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let lower = name.to_lowercase();
    candidates
        .map(|c| (distance(&lower, &c.to_lowercase()), c))
        .filter(|(d, c)| *d <= 2.max(name.len() / 4) && *c != name)
        .min()
        .map(|(_, c)| format!("did you mean `{c}`?"))
}

fn push_description(docs: &mut Vec<String>, description: Option<&String>) {
    if let Some(d) = description {
        docs.push(d.clone());
    }
}

struct Planner<'a> {
    model: &'a Model,
    sources: &'a [Source],
    config: &'a Config,
    diags: Vec<Diagnostic>,
    /// GraphQL type name → Rust name of the generated item or alias.
    names: HashMap<String, String>,
    types: Namer,
    fns: Namer,
    /// Edges `(type, field)` whose struct field is boxed.
    boxed_edges: HashSet<(String, String)>,
    boxed_types: HashSet<String>,
    paths: Option<Paths>,
}

/// Plan the code for `model`, or return every problem found.
pub(crate) fn plan(
    model: &Model,
    sources: &[Source],
    config: &Config,
    sdl: Vec<SdlEmbed>,
) -> Result<Plan, Vec<Diagnostic>> {
    let mut p = Planner {
        model,
        sources,
        config,
        diags: Vec::new(),
        names: HashMap::new(),
        types: Namer::pascal(),
        fns: Namer::snake(),
        boxed_edges: HashSet::new(),
        boxed_types: HashSet::new(),
        paths: None,
    };
    p.validate_config();
    p.check_scalars();
    if !p.diags.is_empty() {
        return Err(p.diags);
    }
    p.name_types();
    if !p.diags.is_empty() {
        return Err(p.diags);
    }
    p.find_boxes();
    // Aux names: argument structs, keys and traits, claimed after every
    // schema type so schema names never get suffixes because of them.
    let mut plan = Plan {
        paths: Paths::new(|_| false),
        layout: config.layout,
        derives: config.derives.clone(),
        enum_derives: config.enum_derives.clone(),
        scalars: Vec::new(),
        enums: Vec::new(),
        inputs: Vec::new(),
        objects: Vec::new(),
        abstracts: Vec::new(),
        keys: Vec::new(),
        args: Vec::new(),
        traits: Vec::new(),
        coercions: Vec::new(),
        properties: Vec::new(),
        sdl,
    };
    let aux = p.claim_aux_names();
    let types = &p.types;
    let fns = &p.fns;
    p.paths = Some(Paths::new(|n| types.is_taken(n) || fns.is_taken(n)));
    p.build(&mut plan, &aux);
    p.check_attribute_targets(&plan);
    if !p.diags.is_empty() {
        return Err(p.diags);
    }
    plan.paths = p.paths.take().expect("paths are set");
    Ok(plan)
}

/// Aux names claimed for one type.
#[derive(Default)]
struct Aux {
    args: HashMap<String, String>,
    fields_trait: Option<(String, String)>,
    parent_ref: Option<String>,
    entity_trait: Option<(String, String)>,
    key: Option<String>,
}

impl<'a> Planner<'a> {
    fn loc(&self, pos: Pos) -> crate::error::Location {
        model::location(self.sources, pos)
    }

    fn sorted_types(&self) -> Vec<&'a TypeDef> {
        let model: &'a Model = self.model;
        let mut types: Vec<&'a TypeDef> = model.types.iter().filter(|t| !t.builtin).collect();
        types.sort_by(|a, b| a.name.cmp(&b.name));
        types
    }

    fn type_names(&self) -> impl Iterator<Item = &str> {
        self.model.types.iter().map(|t| t.name.as_str())
    }

    // ------------------------------------------------------------------
    // Configuration and scalars
    // ------------------------------------------------------------------

    fn config_error(&mut self, message: String, help: Option<String>) {
        let mut d = Diagnostic::config(message);
        d.help = help;
        self.diags.push(d);
    }

    fn unknown_type(&mut self, option: &str, name: &str) {
        let help = did_you_mean(name, self.type_names());
        self.config_error(format!("{option}: the schema has no type `{name}`"), help);
    }

    #[allow(clippy::too_many_lines)]
    fn validate_config(&mut self) {
        let config = self.config;
        for (name, scalar) in &config.scalars {
            match self.model.get(name) {
                Some(t) if t.kind == Kind::Scalar => {
                    if t.builtin && scalar.coercion.is_some() {
                        self.config_error(
                            format!("scalar(\"{name}\"): built-in scalars cannot have a coercion"),
                            Some("remove `.coercion(..)`; only the Rust type of a built-in scalar can be changed".into()),
                        );
                    }
                }
                Some(t) => self.config_error(
                    format!(
                        "scalar(\"{name}\"): `{name}` is {}, not a scalar",
                        t.kind.describe()
                    ),
                    Some(format!(
                        "map it with `Config::map_type(\"{name}\", ..)` instead"
                    )),
                ),
                None => self.unknown_type(&format!("scalar(\"{name}\")"), name),
            }
        }
        for name in config.type_map.keys() {
            match self.model.get(name) {
                Some(t) if t.kind == Kind::Scalar => self.config_error(
                    format!("map_type(\"{name}\"): `{name}` is a scalar"),
                    Some(format!(
                        "map scalars with `Config::scalar(\"{name}\", ScalarType::new(..))`"
                    )),
                ),
                Some(_) => {}
                None => self.unknown_type(&format!("map_type(\"{name}\")"), name),
            }
        }
        for (name, rust) in &config.renames {
            let valid = rust
                .chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
                && rust.chars().all(|c| c.is_alphanumeric() || c == '_');
            match self.model.get(name) {
                Some(t) if t.builtin => self.config_error(
                    format!("rename_type(\"{name}\"): built-in scalars have no generated type"),
                    None,
                ),
                Some(_) if !valid => self.config_error(
                    format!(
                        "rename_type(\"{name}\", \"{rust}\"): `{rust}` is not a Rust identifier"
                    ),
                    None,
                ),
                Some(_) => {}
                None => self.unknown_type(&format!("rename_type(\"{name}\")"), name),
            }
        }
        for (coordinate, mode) in &config.fields {
            let option = format!("{}(\"{coordinate}\")", mode.option());
            let Some((type_name, field)) = coordinate.split_once('.') else {
                self.config_error(
                    format!("{option}: expected a field coordinate `Type.field` or `Type.*`"),
                    None,
                );
                continue;
            };
            if mode.is_stream() && field == "*" {
                self.config_error(
                    format!("{option}: expected a field coordinate `Type.field`"),
                    Some("name each list field: an async-list resolver streams one list field's items".into()),
                );
                continue;
            }
            let Some(t) = self.model.get(type_name) else {
                self.unknown_type(&option, type_name);
                continue;
            };
            if t.kind != Kind::Object {
                self.config_error(
                    format!(
                        "{option}: `{type_name}` is {}; resolvers are registered on object types",
                        t.kind.describe()
                    ),
                    None,
                );
                continue;
            }
            if field != "*" && t.field(field).is_none() {
                let help = did_you_mean(field, t.fields.iter().map(|f| f.name.as_str()));
                self.config_error(
                    format!("{option}: type `{type_name}` has no field `{field}`"),
                    help,
                );
                continue;
            }
            if *mode == FieldMode::Property && self.model.root_operation(type_name).is_some() {
                self.config_error(
                    format!("{option}: root fields have no parent value for the property resolver to read"),
                    None,
                );
            }
            if mode.is_stream()
                && let Some(f) = t.field(field)
            {
                // Located at the field's type in the SDL, where it is
                // declared not to be a list (or on the subscription root).
                if self.model.root_operation(type_name) == Some(OperationType::Subscription) {
                    self.diags.push(
                        Diagnostic::new(
                            self.loc(f.pos),
                            format!(
                                "{option}: `{type_name}.{field}` is a subscription root field, whose values come from its subscribe method's event stream; an async-list resolver streams the items of a list field of a query, mutation or object type"
                            ),
                        )
                        .help("remove the option (each subscription field is a stream already; `Config::subscription_event` maps its events)"),
                    );
                } else if f.ty.list_item().is_none() {
                    self.diags.push(
                        Diagnostic::new(
                            self.loc(f.ty_pos),
                            format!(
                                "{option}: `{type_name}.{field}` is `{}`, not a list; an async-list resolver streams the items of a list field",
                                f.ty
                            ),
                        )
                        .help(format!(
                            "make the field a list in the SDL, or resolve it with `Config::resolve(\"{coordinate}\")`"
                        )),
                    );
                }
            }
        }
        for coordinate in config.subscription_events.keys() {
            let option = format!("subscription_event(\"{coordinate}\")");
            let Some((type_name, field)) = coordinate.split_once('.') else {
                self.config_error(
                    format!("{option}: expected a field coordinate `Subscription.field`"),
                    None,
                );
                continue;
            };
            let Some(t) = self.model.get(type_name) else {
                self.unknown_type(&option, type_name);
                continue;
            };
            if self.model.root_operation(type_name) != Some(OperationType::Subscription) {
                self.config_error(
                    format!(
                        "{option}: `{type_name}` is not the subscription root; only subscription fields have a per-event step"
                    ),
                    None,
                );
                continue;
            }
            if t.field(field).is_none() {
                let help = did_you_mean(field, t.fields.iter().map(|f| f.name.as_str()));
                self.config_error(
                    format!("{option}: type `{type_name}` has no field `{field}`"),
                    help,
                );
            }
        }
        for name in &config.async_entities {
            match self.model.get(name) {
                Some(t) if t.is_resolvable_entity() => {}
                Some(_) => self.config_error(
                    format!(
                        "entity_async(\"{name}\"): `{name}` is not an entity with a resolvable @key"
                    ),
                    None,
                ),
                None => self.unknown_type(&format!("entity_async(\"{name}\")"), name),
            }
        }
        let mut attribute_targets: Vec<&String> = config
            .attributes
            .iter()
            .map(|(t, _)| t)
            .filter(|t| *t != "*")
            .collect();
        attribute_targets.dedup();
        for name in attribute_targets {
            if self.model.get(name).is_none() {
                self.unknown_type(&format!("type_attribute(\"{name}\")"), name);
            }
        }
        for extra in &config.extra_fields {
            let option = format!("extra_field(\"{}\", \"{}\")", extra.type_name, extra.key);
            match self.model.get(&extra.type_name) {
                Some(t) if t.kind != Kind::Object => self.config_error(
                    format!(
                        "{option}: `{}` is {}, not an object type",
                        t.name,
                        t.kind.describe()
                    ),
                    None,
                ),
                Some(_) if config.type_map.contains_key(&extra.type_name) => self.config_error(
                    format!(
                        "{option}: `{}` is mapped to an existing Rust type",
                        extra.type_name
                    ),
                    Some("add the field to that type instead".into()),
                ),
                Some(t) if t.field(&extra.key).is_some() => self.config_error(
                    format!(
                        "{option}: `{}` already has a field `{}` in the schema",
                        t.name, extra.key
                    ),
                    None,
                ),
                Some(_) => {}
                None => self.unknown_type(&option, &extra.type_name),
            }
        }
    }

    /// Every type named by `type_attribute` has a generated struct or enum
    /// to put the attribute on (spec/Options.tla `NoOptionIgnored`).
    fn check_attribute_targets(&mut self, plan: &Plan) {
        let emitted: HashSet<&str> = plan
            .enums
            .iter()
            .map(|e| e.name.as_str())
            .chain(plan.inputs.iter().map(|s| s.name.as_str()))
            .chain(plan.objects.iter().map(|s| s.name.as_str()))
            .chain(plan.abstracts.iter().map(|a| a.name.as_str()))
            .collect();
        let mut reported = HashSet::new();
        for (name, _) in &self.config.attributes {
            if name == "*" || emitted.contains(name.as_str()) || !reported.insert(name) {
                continue;
            }
            let Some(t) = self.model.get(name) else {
                continue; // reported by validate_config
            };
            let why = if let Some(target) = self.config.type_map.get(name) {
                format!("it is mapped to `{target}`")
            } else if t.kind == Kind::Scalar {
                "it is a scalar".to_owned()
            } else {
                "every field is a resolver method".to_owned()
            };
            self.config_error(
                format!(
                    "type_attribute(\"{name}\"): `{name}` has no generated type to put an attribute on: {why}"
                ),
                None,
            );
        }
    }

    /// Every custom scalar a field, argument or input field uses must have
    /// a Rust type.
    fn check_scalars(&mut self) {
        let mut used = HashSet::new();
        for t in &self.model.types {
            for f in &t.fields {
                used.insert(f.ty.base());
                used.extend(f.args.iter().map(|a| a.ty.base()));
            }
            used.extend(t.input_fields.iter().map(|f| f.ty.base()));
        }
        let mut missing: Vec<&TypeDef> = self
            .model
            .types
            .iter()
            .filter(|t| {
                t.kind == Kind::Scalar
                    && !t.builtin
                    && used.contains(t.name.as_str())
                    && !self.config.scalars.contains_key(&t.name)
            })
            .collect();
        missing.sort_by_key(|t| (t.pos.source, t.pos.offset));
        for t in missing {
            let d = Diagnostic::new(
                self.loc(t.pos),
                format!("custom scalar `{}` has no Rust type", t.name),
            )
            .help(format!(
                "configure one: `Config::scalar(\"{}\", ScalarType::new(\"path::to::Type\"))` \
                 (`artemis_server::Value` passes any value through)",
                t.name
            ));
            self.diags.push(d);
        }
    }

    // ------------------------------------------------------------------
    // Names and boxes
    // ------------------------------------------------------------------

    fn name_types(&mut self) {
        self.types.reserve("Resolvers");
        self.types.reserve("ResolverFuture");
        for name in [
            "register",
            "register_schema",
            "input_field_or_default",
            "with_typename",
            "unknown_abstract_type",
            "key_field",
            "missing_key",
            "one_of_error",
        ] {
            self.fns.reserve(name);
        }
        let sorted = self.sorted_types();
        let generated: Vec<String> = sorted
            .iter()
            .map(|t| rust_type_ident(&pascal_case(&t.name)))
            .collect();
        let types: Vec<TypeName<'_>> = sorted
            .iter()
            .zip(&generated)
            .map(|(t, generated)| TypeName {
                generated,
                rename: self.config.renames.get(&t.name).map(String::as_str),
            })
            .collect();
        match decide_type_names(&mut self.types, &types) {
            Ok(names) => {
                for (t, rust) in sorted.iter().zip(names) {
                    self.names.insert(t.name.clone(), rust);
                }
            }
            Err(conflicts) => {
                for (i, conflict) in conflicts {
                    let name = &sorted[i].name;
                    let rename = types[i].rename.unwrap_or_default();
                    let option = format!("rename_type(\"{name}\", \"{rename}\")");
                    let d = match conflict {
                        RenameConflict::Keyword => {
                            Diagnostic::config(format!("{option}: `{rename}` is a Rust keyword"))
                        }
                        RenameConflict::Reserved => Diagnostic::config(format!(
                            "{option}: `{rename}` is the name of an item the generator emits"
                        ))
                        .help("choose another name"),
                        RenameConflict::Rename(j) => Diagnostic::config(format!(
                            "{option}: `rename_type(\"{}\", \"{rename}\")` gives another type the same name",
                            sorted[j].name
                        )),
                        RenameConflict::Generated(j) => Diagnostic::config(format!(
                            "{option}: `{rename}` is the generated name of type `{}`",
                            sorted[j].name
                        ))
                        .help(format!(
                            "choose another name, or rename `{}` too",
                            sorted[j].name
                        )),
                    };
                    self.diags.push(d);
                }
            }
        }
    }

    fn mapped(&self, name: &str) -> bool {
        self.config.type_map.contains_key(name)
    }

    /// What `t.field` becomes (see [`classify`]).
    fn role(&self, t: &TypeDef, field: &model::Field) -> FieldRole {
        classify(
            FieldFacts {
                root: self.model.root_operation(&t.name).is_some(),
                args: !field.args.is_empty(),
                external: field.external,
            },
            self.config.field_mode(&t.name, &field.name),
        )
    }

    /// Is `t.field` a struct field (not a resolver method)?
    fn is_property(&self, t: &TypeDef, field: &model::Field) -> bool {
        self.role(t, field).is_property()
    }

    /// Strongly connected components over by-value containment (struct
    /// fields and `oneOf` variants that are not lists, and abstract enums'
    /// members); a containment edge inside a component is boxed.
    fn find_boxes(&mut self) {
        let nodes: Vec<&TypeDef> = self
            .model
            .types
            .iter()
            .filter(|t| {
                matches!(
                    t.kind,
                    Kind::Object | Kind::InputObject | Kind::Interface | Kind::Union
                ) && !self.mapped(&t.name)
            })
            .collect();
        let index: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, t)| (t.name.as_str(), i))
            .collect();
        // (target, boxable field)
        let mut edges: Vec<Vec<(usize, Option<String>)>> = vec![Vec::new(); nodes.len()];
        for (i, t) in nodes.iter().enumerate() {
            let mut add = |ty: &TypeRef, field: Option<&str>| {
                if !ty.has_list()
                    && let Some(&j) = index.get(ty.base())
                {
                    edges[i].push((j, field.map(str::to_owned)));
                }
            };
            match t.kind {
                Kind::Object => {
                    for f in t.fields.iter().filter(|f| self.is_property(t, f)) {
                        add(&f.ty, Some(&f.name));
                    }
                }
                Kind::InputObject => {
                    for f in &t.input_fields {
                        add(&f.ty, Some(&f.name));
                    }
                }
                Kind::Union => {
                    for (m, _) in &t.members {
                        add(&TypeRef::Named(m.clone()), None);
                    }
                }
                Kind::Interface => {
                    for m in self.model.implementers(&t.name) {
                        add(&TypeRef::Named(m.name.clone()), None);
                    }
                }
                _ => {}
            }
        }
        let component = tarjan(&edges);
        for (i, out) in edges.iter().enumerate() {
            for (j, field) in out {
                if let Some(field) = field
                    && component[i] == component[*j]
                {
                    self.boxed_edges
                        .insert((nodes[i].name.clone(), field.clone()));
                    self.boxed_types.insert(nodes[*j].name.clone());
                }
            }
        }
    }

    fn claim_aux_names(&mut self) -> HashMap<String, Aux> {
        let mut aux: HashMap<String, Aux> = HashMap::new();
        let types: Vec<&TypeDef> = self.sorted_types();
        for t in types {
            let rust = self.names[&t.name].clone();
            let entry = aux.entry(t.name.clone()).or_default();
            if t.kind == Kind::Object {
                let methods: Vec<_> = t
                    .fields
                    .iter()
                    .filter(|f| !self.is_property(t, f))
                    .collect();
                for f in &methods {
                    if !f.args.is_empty() {
                        let name = self
                            .types
                            .claim(&format!("{rust}{}Args", pascal_case(&f.name)));
                        entry.args.insert(f.name.clone(), name);
                    }
                }
                if !methods.is_empty() {
                    let name = self.types.claim(&format!("{rust}Resolvers"));
                    let func = self.fns.claim(&format!("register_{}", snake_case(&rust)));
                    entry.fields_trait = Some((name, func));
                    if self.model.root_operation(&t.name).is_none() && !self.mapped(&t.name) {
                        entry.parent_ref = Some(self.types.claim(&format!("{rust}Ref")));
                    }
                }
            }
            if matches!(t.kind, Kind::Object | Kind::Interface) && t.is_resolvable_entity() {
                entry.key = Some(self.types.claim(&format!("{rust}Key")));
                let name = self.types.claim(&format!("{rust}Entity"));
                let func = self
                    .fns
                    .claim(&format!("register_{}_entity", snake_case(&rust)));
                entry.entity_trait = Some((name, func));
            }
        }
        aux
    }

    // ------------------------------------------------------------------
    // Rust types
    // ------------------------------------------------------------------

    fn paths(&self) -> &Paths {
        self.paths
            .as_ref()
            .expect("paths are set before types are written")
    }

    /// The Rust type of named type `name`.
    fn base(&self, name: &str) -> String {
        if let Some(scalar) = self.config.scalars.get(name)
            && self.model.get(name).is_some_and(|t| t.builtin)
        {
            return scalar.rust_type.clone();
        }
        match name {
            "Int" => "i32".to_owned(),
            "Float" => "f64".to_owned(),
            "Boolean" => "bool".to_owned(),
            "String" | "ID" => self.paths().get(Rt::String).to_owned(),
            _ => self.names[name].clone(),
        }
    }

    fn ty(&self, ty: &TypeRef, boxed: bool) -> String {
        self.ty_with(ty, boxed, &|n| self.base(n))
    }

    fn ty_with(&self, ty: &TypeRef, boxed: bool, base: &dyn Fn(&str) -> String) -> String {
        match ty {
            TypeRef::NonNull(inner) => self.non_null(inner, boxed, base),
            other => format!(
                "{}<{}>",
                self.paths().get(Rt::Option),
                self.non_null(other, boxed, base)
            ),
        }
    }

    fn non_null(&self, ty: &TypeRef, boxed: bool, base: &dyn Fn(&str) -> String) -> String {
        match ty {
            TypeRef::Named(n) if boxed => format!("{}<{}>", self.paths().get(Rt::Box), base(n)),
            TypeRef::Named(n) => base(n),
            TypeRef::List(inner) => format!(
                "{}<{}>",
                self.paths().get(Rt::Vec),
                self.ty_with(inner, false, base)
            ),
            TypeRef::NonNull(inner) => self.non_null(inner, boxed, base),
        }
    }

    /// Borrowed return type for a `{Type}Ref<'a>` accessor when the GraphQL
    /// field can be read zero-copy via `input_field_ref`.
    fn ref_ty_for_graphql(&self, ty: &TypeRef) -> Option<String> {
        let (non_null, inner) = match ty {
            TypeRef::NonNull(inner) => (true, inner.as_ref()),
            other => (false, other),
        };
        let TypeRef::Named(name) = inner else {
            return None;
        };
        let borrowed = if matches!(name.as_str(), "String" | "ID")
            && !self.config.scalars.contains_key(name)
        {
            "&'a str".to_owned()
        } else {
            let scalar = self.config.scalars.get(name)?;
            match scalar.rust_type.trim() {
                "String" | "::std::string::String" => "&'a str".to_owned(),
                "Value" | "artemis_server::Value" | "::artemis_server::Value" => {
                    format!("&'a {}", self.paths().get(Rt::Value))
                }
                _ => return None,
            }
        };
        Some(if non_null {
            borrowed
        } else {
            format!("{}<{borrowed}>", self.paths().get(Rt::Option))
        })
    }

    /// Borrowed return type for a `Config::extra_field` on `{Type}Ref<'a>`.
    fn ref_ty_for_extra(&self, rust_type: &str) -> Option<String> {
        match rust_type.trim() {
            "String" | "::std::string::String" => Some("&'a str".to_owned()),
            "Option<String>" | "Option<::std::string::String>" => {
                Some(format!("{}<&'a str>", self.paths().get(Rt::Option)))
            }
            "Value" | "artemis_server::Value" | "::artemis_server::Value" => {
                Some(format!("&'a {}", self.paths().get(Rt::Value)))
            }
            "Option<Value>" | "Option<artemis_server::Value>" => Some(format!(
                "{}<&'a {}>",
                self.paths().get(Rt::Option),
                self.paths().get(Rt::Value)
            )),
            _ => None,
        }
    }

    // ------------------------------------------------------------------
    // Items
    // ------------------------------------------------------------------

    fn attrs(&self, name: &str) -> Vec<String> {
        self.config
            .attributes_for(name)
            .map(str::to_owned)
            .collect()
    }

    fn type_docs(t: &TypeDef, note: String) -> Vec<String> {
        let mut docs = Vec::new();
        push_description(&mut docs, t.description.as_ref());
        docs.push(note);
        docs
    }

    /// Build a direct Rust expression for `value` of GraphQL type `ty` (for
    /// `input_field_or_else`), avoiding a temporary `Value` + `FromValue`
    /// round-trip. Returns `None` for custom scalars, mapped types, `@oneOf`
    /// inputs, or deprecated enum variants / fields (which fall back to
    /// `input_field_or_default`).
    #[allow(clippy::too_many_lines)]
    fn typed_default(&self, ty: &TypeRef, boxed: bool, value: &Value) -> Option<String> {
        let (non_null, inner) = match ty {
            TypeRef::NonNull(inner) => (true, inner.as_ref()),
            other => (false, other),
        };
        if matches!(value, Value::Null) {
            return (!non_null).then(|| "None".to_owned());
        }
        let expr = match inner {
            TypeRef::NonNull(_) => unreachable!("nested NonNull"),
            TypeRef::List(elem) => {
                let items: &[Value] = match value {
                    Value::List(items) => items.as_slice(),
                    other => std::slice::from_ref(other),
                };
                if items.is_empty() {
                    format!("{}::new()", self.paths().get(Rt::Vec))
                } else {
                    let rendered: Option<Vec<String>> = items
                        .iter()
                        .map(|item| self.typed_default(elem, false, item))
                        .collect();
                    format!("vec![{}]", rendered?.join(", "))
                }
            }
            TypeRef::Named(name) => {
                let raw = match name.as_str() {
                    "Int" if !self.config.scalars.contains_key(name) => {
                        let i = i32::try_from(value.as_i64()?).ok()?;
                        i.to_string()
                    }
                    "Float" if !self.config.scalars.contains_key(name) => {
                        let f = value.as_f64()?;
                        format!("{f:?}")
                    }
                    "Boolean" if !self.config.scalars.contains_key(name) => {
                        value.as_bool()?.to_string()
                    }
                    "String" | "ID" if !self.config.scalars.contains_key(name) => {
                        let Value::String(s) = value else {
                            return None;
                        };
                        format!("{s:?}.to_owned()")
                    }
                    _ => {
                        if self.mapped(name) {
                            return None;
                        }
                        let def = self.model.get(name)?;
                        match def.kind {
                            Kind::Enum => {
                                let Value::Enum(vname) = value else {
                                    return None;
                                };
                                let mut namer = Namer::pascal();
                                let mut variant = None;
                                for v in &def.values {
                                    let rust = namer.claim(&rust_type_ident(&pascal_case(&v.name)));
                                    if v.name == *vname {
                                        if v.deprecated.is_some() {
                                            return None;
                                        }
                                        variant = Some(rust);
                                        break;
                                    }
                                }
                                format!("{}::{}", self.names[name], variant?)
                            }
                            Kind::InputObject if !def.one_of => {
                                let Value::Object(map) = value else {
                                    return None;
                                };
                                let mut namer = Namer::snake();
                                let mut fields = Vec::with_capacity(def.input_fields.len());
                                for f in &def.input_fields {
                                    if f.deprecated.is_some() {
                                        return None;
                                    }
                                    let rust = namer.claim(&rust_field_ident(&snake_case(&f.name)));
                                    let f_boxed = !self.boxed_edges.is_empty()
                                        && self
                                            .boxed_edges
                                            .contains(&(def.name.clone(), f.name.clone()));
                                    let f_expr = if let Some(v) = map.get(&f.name) {
                                        self.typed_default(&f.ty, f_boxed, v)?
                                    } else if let Some((def_val, _)) = &f.default {
                                        self.typed_default(&f.ty, f_boxed, def_val)?
                                    } else if !matches!(f.ty, TypeRef::NonNull(_)) {
                                        "None".to_owned()
                                    } else {
                                        return None;
                                    };
                                    fields.push(format!("{rust}: {f_expr}"));
                                }
                                if fields.is_empty() {
                                    format!("{} {{}}", self.names[name])
                                } else {
                                    format!("{} {{ {} }}", self.names[name], fields.join(", "))
                                }
                            }
                            _ => return None,
                        }
                    }
                };
                if boxed {
                    format!("{}::new({raw})", self.paths().get(Rt::Box))
                } else {
                    raw
                }
            }
        };
        Some(if non_null {
            expr
        } else {
            format!("Some({expr})")
        })
    }

    /// The fields of an input object, or (`what` = `"argument"`) the
    /// arguments of a field.
    fn input_fields(
        &self,
        t: &TypeDef,
        values: &[model::InputValue],
        one_of: bool,
        what: &str,
    ) -> Vec<FieldItem> {
        let mut namer = if one_of {
            Namer::pascal()
        } else {
            Namer::snake()
        };
        values
            .iter()
            .map(|v| {
                let rust = if one_of {
                    namer.claim(&rust_type_ident(&pascal_case(&v.name)))
                } else {
                    namer.claim(&rust_field_ident(&snake_case(&v.name)))
                };
                let boxed = !self.boxed_edges.is_empty()
                    && self.boxed_edges.contains(&(t.name.clone(), v.name.clone()));
                // A `oneOf` variant holds the value of its (nullable) field.
                let ty = match &v.ty {
                    TypeRef::NonNull(_) => v.ty.clone(),
                    other if one_of => TypeRef::NonNull(Box::new(other.clone())),
                    other => other.clone(),
                };
                let mut docs = Vec::new();
                push_description(&mut docs, v.description.as_ref());
                if let Some((_, text)) = &v.default {
                    if docs.is_empty() {
                        docs.push(format!("The {what} `{}`.", v.name));
                    }
                    docs.push(format!("Default: `{text}`."));
                }
                let default = v.default.as_ref().map(|(value, _)| {
                    if what == "field" && !one_of {
                        self.typed_default(&ty, boxed, value)
                            .map_or_else(|| DefaultExpr::Value(value.clone()), DefaultExpr::Typed)
                    } else {
                        DefaultExpr::Value(value.clone())
                    }
                });
                FieldItem {
                    key: v.name.clone(),
                    rust,
                    ty: self.ty(&ty, boxed),
                    ref_ty: None,
                    docs,
                    deprecated: v.deprecated.clone(),
                    default,
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_lines)]
    fn build(&mut self, plan: &mut Plan, aux: &HashMap<String, Aux>) {
        let referenced: HashSet<&str> = self
            .model
            .types
            .iter()
            .flat_map(|t| t.fields.iter().map(|f| f.ty.base()))
            .collect();
        for t in self.sorted_types() {
            let rust = self.names[&t.name].clone();
            if let Some(target) = self.config.type_map.get(&t.name) {
                plan.scalars.push(ScalarItem {
                    rust,
                    target: target.clone(),
                    docs: Self::type_docs(
                        t,
                        format!(
                            "The GraphQL {} `{}`, mapped to `{target}`.",
                            kind_word(t.kind),
                            t.name
                        ),
                    ),
                });
            } else {
                match t.kind {
                    Kind::Scalar => {
                        if let Some(scalar) = self.config.scalars.get(&t.name) {
                            plan.scalars.push(ScalarItem {
                                rust,
                                target: scalar.rust_type.clone(),
                                docs: Self::type_docs(
                                    t,
                                    format!("The GraphQL scalar `{}`.", t.name),
                                ),
                            });
                            if let Some((ser, parse)) = &scalar.coercion {
                                plan.coercions
                                    .push((t.name.clone(), ser.clone(), parse.clone()));
                            }
                        }
                    }
                    Kind::Enum => {
                        let mut namer = Namer::pascal();
                        let values = t
                            .values
                            .iter()
                            .map(|v| {
                                let mut docs = Vec::new();
                                push_description(&mut docs, v.description.as_ref());
                                docs.push(format!("`{}`", v.name));
                                EnumValueItem {
                                    name: v.name.clone(),
                                    rust: namer.claim(&rust_type_ident(&pascal_case(&v.name))),
                                    docs,
                                    deprecated: v.deprecated.clone(),
                                }
                            })
                            .collect();
                        plan.enums.push(EnumItem {
                            name: t.name.clone(),
                            rust,
                            docs: Self::type_docs(t, format!("The GraphQL enum `{}`.", t.name)),
                            attrs: self.attrs(&t.name),
                            values,
                        });
                    }
                    Kind::InputObject => {
                        let note = if t.one_of {
                            format!(
                                "The GraphQL `@oneOf` input object `{}`: exactly one field is set.",
                                t.name
                            )
                        } else {
                            format!("The GraphQL input object `{}`.", t.name)
                        };
                        plan.inputs.push(StructItem {
                            name: t.name.clone(),
                            rust,
                            docs: Self::type_docs(t, note),
                            attrs: self.attrs(&t.name),
                            fields: self.input_fields(t, &t.input_fields, t.one_of, "field"),
                            one_of: t.one_of,
                            boxed: self.boxed_types.contains(&t.name),
                            parent_ref: None,
                        });
                    }
                    Kind::Object => {
                        let is_root = self.model.root_operation(&t.name).is_some();
                        let has_ref = aux[&t.name].parent_ref.is_some();
                        let mut namer = Namer::snake();
                        let mut fields: Vec<FieldItem> = t
                            .fields
                            .iter()
                            .filter(|f| self.is_property(t, f))
                            .map(|f| {
                                let mut docs = Vec::new();
                                push_description(&mut docs, f.description.as_ref());
                                let boxed = !self.boxed_edges.is_empty()
                                    && self.boxed_edges.contains(&(t.name.clone(), f.name.clone()));
                                FieldItem {
                                    key: f.name.clone(),
                                    rust: namer.claim(&rust_field_ident(&snake_case(&f.name))),
                                    ty: self.ty(&f.ty, boxed),
                                    ref_ty: has_ref
                                        .then(|| self.ref_ty_for_graphql(&f.ty))
                                        .flatten(),
                                    docs,
                                    deprecated: f.deprecated.clone(),
                                    default: None,
                                }
                            })
                            .collect();
                        for extra in self
                            .config
                            .extra_fields
                            .iter()
                            .filter(|e| e.type_name == t.name)
                        {
                            fields.push(FieldItem {
                                key: extra.key.clone(),
                                rust: namer.claim(&rust_field_ident(&snake_case(&extra.key))),
                                ty: extra.rust_type.clone(),
                                ref_ty: has_ref
                                    .then(|| self.ref_ty_for_extra(&extra.rust_type))
                                    .flatten(),
                                docs: vec![format!(
                                    "Not in the schema: carried in the object value as `{}` for resolvers to read (`Config::extra_field`).",
                                    extra.key
                                )],
                                deprecated: None,
                                default: None,
                            });
                        }
                        let mut note = format!("The GraphQL object type `{}`.", t.name);
                        if let Some((trait_name, _)) = &aux[&t.name].fields_trait {
                            let resolved: Vec<String> = t
                                .fields
                                .iter()
                                .filter(|f| !self.is_property(t, f))
                                .map(|f| format!("`{}`", f.name))
                                .collect();
                            let _ = write!(
                                note,
                                " Resolved by [`{trait_name}`]: {}.",
                                resolved.join(", ")
                            );
                        }
                        if !(is_root && fields.is_empty() && !referenced.contains(t.name.as_str()))
                        {
                            plan.objects.push(StructItem {
                                name: t.name.clone(),
                                rust,
                                docs: Self::type_docs(t, note),
                                attrs: self.attrs(&t.name),
                                fields,
                                one_of: false,
                                boxed: self.boxed_types.contains(&t.name),
                                parent_ref: aux[&t.name].parent_ref.clone(),
                            });
                        }
                    }
                    Kind::Interface | Kind::Union => {
                        let mut members: Vec<&TypeDef> = if t.kind == Kind::Union {
                            t.members
                                .iter()
                                .filter_map(|(m, _)| self.model.get(m))
                                .collect()
                        } else {
                            let mut m: Vec<_> = self.model.implementers(&t.name).collect();
                            m.sort_by(|a, b| a.name.cmp(&b.name));
                            m
                        };
                        members.dedup_by(|a, b| a.name == b.name);
                        let members = members
                            .into_iter()
                            .map(|m| {
                                let r = self.names[&m.name].clone();
                                (m.name.clone(), r.clone(), r)
                            })
                            .collect();
                        let what = if t.kind == Kind::Union {
                            "union"
                        } else {
                            "interface"
                        };
                        plan.abstracts.push(AbstractItem {
                            name: t.name.clone(),
                            rust,
                            docs: Self::type_docs(
                                t,
                                format!(
                                    "The GraphQL {what} `{}`: one variant per {}. Its value carries `__typename`, which the executor resolves the concrete type from.",
                                    t.name,
                                    if t.kind == Kind::Union { "member type" } else { "implementing object type" }
                                ),
                            ),
                            attrs: self.attrs(&t.name),
                            members,
                            boxed: self.boxed_types.contains(&t.name),
                        });
                    }
                }
            }
            let entry = &aux[&t.name];
            if t.kind == Kind::Object {
                self.plan_methods(plan, t, entry);
            }
            if let (Some(key), Some((trait_name, func))) = (&entry.key, &entry.entity_trait) {
                self.plan_entity(plan, t, key, trait_name, func);
            }
        }
        for t in self.sorted_types() {
            if t.kind != Kind::Object {
                continue;
            }
            // Only a field with arguments can need `default_resolver`.
            for f in t.fields.iter().filter(|f| !f.args.is_empty()) {
                if self.role(t, f)
                    == (FieldRole::Property {
                        default_resolver: true,
                    })
                {
                    plan.properties.push((t.name.clone(), f.name.clone()));
                }
            }
        }
    }

    fn plan_methods(&mut self, plan: &mut Plan, t: &TypeDef, aux: &Aux) {
        let Some((trait_name, register_fn)) = &aux.fields_trait else {
            return;
        };
        let rust = &self.names[&t.name];
        let root = self.model.root_operation(&t.name);
        let is_root = root.is_some();
        let subscription = root == Some(OperationType::Subscription);
        let mut namer = Namer::snake();
        let mut methods = Vec::new();
        for f in t.fields.iter().filter(|f| !self.is_property(t, f)) {
            let args = aux.args.get(&f.name).cloned();
            if let Some(args_name) = &args {
                let mut docs = vec![format!("The arguments of `{}.{}`.", t.name, f.name)];
                if let Some(d) = &f.description {
                    docs.push(d.clone());
                }
                let fields = self.input_fields(t, &f.args, false, "argument");
                plan.args.push(ArgsItem {
                    rust: args_name.clone(),
                    docs,
                    attrs: self.attrs("*"),
                    fields,
                });
            }
            let rust_name = namer.claim(&rust_field_ident(&snake_case(&f.name)));
            let event = if subscription {
                self.config
                    .subscription_events
                    .get(&format!("{}.{}", t.name, f.name))
                    .map(|step| EventMethod {
                        rust: namer
                            .claim(&rust_field_ident(&format!("{}_event", snake_case(&f.name)))),
                        ty: step.rust.clone(),
                        is_async: step.is_async,
                    })
            } else {
                None
            };
            let role = self.role(t, f);
            let (is_async, stream) = match role {
                FieldRole::Method { is_async, stream } => (is_async, stream),
                FieldRole::Property { .. } => (false, false),
            };
            // An async list's method returns its items' type; a field that
            // is not a list never gets here (`validate_config`).
            let item = if stream { f.ty.list_item() } else { None };
            let mut docs = Vec::new();
            push_description(&mut docs, f.description.as_ref());
            docs.push(method_doc(t, f, item, event.as_ref(), subscription));
            methods.push(Method {
                field: f.name.clone(),
                rust: rust_name,
                docs,
                deprecated: f.deprecated.clone(),
                args,
                ret: self.ty(item.unwrap_or(&f.ty), false),
                is_async,
                subscription,
                event,
                stream: item.is_some(),
            });
        }
        let why = if is_root {
            "every root field".to_owned()
        } else {
            "the fields that take arguments or are configured with `Config::resolve`; the others are fields of the struct, read by the default property resolver".to_owned()
        };
        plan.traits.push(TraitItem {
            type_name: t.name.clone(),
            rust: trait_name.clone(),
            register_fn: register_fn.clone(),
            docs: vec![format!(
                "Resolvers of `{}`: {why}. A method missing from the implementation, or with the wrong signature, is a compile error.",
                t.name
            )],
            kind: TraitKind::Fields {
                parent: if is_root {
                    None
                } else if let Some(ref_name) = &aux.parent_ref {
                    Some(ParentParam::Borrowed(ref_name.clone()))
                } else {
                    Some(ParentParam::Owned(rust.clone()))
                },
                methods,
            },
        });
    }

    fn plan_entity(
        &mut self,
        plan: &mut Plan,
        t: &TypeDef,
        key: &str,
        trait_name: &str,
        func: &str,
    ) {
        let keys: Vec<_> = t.keys.iter().filter(|k| k.resolvable).collect();
        let mut variants = Vec::new();
        let mut hashable = true;
        let mut variant_names = Namer::pascal();
        for k in &keys {
            let Some(selection) = self.parse_key(t, k) else {
                continue;
            };
            let mut fields = Vec::new();
            self.key_fields(plan, t, key, &selection, &mut fields, &mut hashable, k.pos);
            let variant = variant_names.claim(&rust_type_ident(&pascal_case(
                &fields
                    .iter()
                    .map(|f: &FieldItem| f.key.as_str())
                    .collect::<Vec<_>>()
                    .join("_"),
            )));
            variants.push((variant, k.fields.clone(), fields));
        }
        let selections: Vec<String> = keys
            .iter()
            .map(|k| format!("`@key(fields: \"{}\")`", k.fields))
            .collect();
        let shape = if variants.len() == 1 {
            KeyShape::Struct(variants.pop().expect("one variant").2)
        } else {
            KeyShape::Enum(variants)
        };
        plan.keys.push(KeyItem {
            type_name: t.name.clone(),
            rust: key.to_owned(),
            docs: vec![format!(
                "The key of entity `{}` ({}): what a representation of it carries.",
                t.name,
                selections.join(", ")
            )],
            derives: self.key_derives(hashable),
            shape,
            top_level: true,
        });
        let ret = format!("{}<{}>", self.paths().get(Rt::Option), self.names[&t.name]);
        let representation = t.fields.iter().any(|f| f.external);
        let mut doc = format!(
            "The reference resolver of entity `{}`: resolves `_entities` representations of it by key. Return `None` for an entity that does not exist.",
            t.name
        );
        if representation {
            doc.push_str(" The type has `@external` fields, so the method also gets the representation: it carries the external fields that `@requires` asks for (`representation.fields()`).");
        }
        plan.traits.push(TraitItem {
            type_name: t.name.clone(),
            rust: trait_name.to_owned(),
            register_fn: func.to_owned(),
            docs: vec![doc],
            kind: TraitKind::Entity {
                key: key.to_owned(),
                ret,
                is_async: self.config.async_entities.contains(&t.name),
                representation,
            },
        });
    }

    fn key_derives(&self, hashable: bool) -> Vec<String> {
        let mut derives = self.config.derives.clone();
        if hashable && derives.iter().any(|d| d == "PartialEq") {
            for d in ["Eq", "Hash"] {
                if !derives.iter().any(|x| x == d) {
                    derives.push(d.to_owned());
                }
            }
        }
        derives
    }

    fn parse_key(&mut self, t: &TypeDef, key: &model::Key) -> Option<ast::SelectionSet> {
        let parsed = ast::parse_executable(&format!("{{{}}}", key.fields));
        let doc = match parsed.into_result() {
            Ok(doc) => doc,
            Err(errors) => {
                let message = format!(
                    "invalid `@key(fields: {:?})` on `{}`: {}",
                    key.fields, t.name, errors[0].message
                );
                self.diags.push(Diagnostic::new(self.loc(key.pos), message));
                return None;
            }
        };
        match doc.definitions.into_iter().next() {
            Some(ast::Definition::Operation(op)) => Some(op.selection_set),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn key_fields(
        &mut self,
        plan: &mut Plan,
        owner: &TypeDef,
        entity_key: &str,
        selection: &ast::SelectionSet,
        out: &mut Vec<FieldItem>,
        hashable: &mut bool,
        pos: Pos,
    ) {
        let mut namer = Namer::snake();
        for s in &selection.selections {
            let ast::Selection::Field(f) = s else {
                let message = format!(
                    "`@key` of `{}` uses a fragment, which code generation does not support",
                    owner.name
                );
                self.diags.push(Diagnostic::new(self.loc(pos), message));
                continue;
            };
            let name = f.name.value.as_str();
            if name == "__typename" {
                continue;
            }
            let Some(field) = owner.field(name) else {
                let help = did_you_mean(name, owner.fields.iter().map(|f| f.name.as_str()));
                let mut d = Diagnostic::new(
                    self.loc(pos),
                    format!(
                        "`@key` selects `{}.{name}`, which does not exist",
                        owner.name
                    ),
                );
                d.help = help;
                self.diags.push(d);
                continue;
            };
            let base_name = field.ty.base();
            let base_def = self.model.get(base_name);
            let ty = match (&f.selection_set, base_def.map(|d| d.kind)) {
                (Some(sub), Some(Kind::Object | Kind::Interface)) => {
                    let nested_def = base_def.expect("checked").clone();
                    let nested = self
                        .types
                        .claim(&format!("{entity_key}{}", pascal_case(name)));
                    let mut fields = Vec::new();
                    let mut nested_hashable = true;
                    self.key_fields(
                        plan,
                        &nested_def,
                        entity_key,
                        sub,
                        &mut fields,
                        &mut nested_hashable,
                        pos,
                    );
                    *hashable &= nested_hashable;
                    plan.keys.push(KeyItem {
                        type_name: nested_def.name.clone(),
                        rust: nested.clone(),
                        docs: vec![format!(
                            "The `{name}` selection of the key of `{}`.",
                            owner.name
                        )],
                        derives: self.key_derives(nested_hashable),
                        shape: KeyShape::Struct(fields),
                        top_level: false,
                    });
                    self.ty_with(&field.ty, false, &|_| nested.clone())
                }
                (None, Some(Kind::Scalar | Kind::Enum)) => {
                    let leaf_hashable = matches!(base_name, "Int" | "String" | "ID" | "Boolean")
                        && !self.config.scalars.contains_key(base_name)
                        || base_def
                            .is_some_and(|d| d.kind == Kind::Enum && !self.mapped(base_name));
                    *hashable &= leaf_hashable;
                    self.ty(&field.ty, false)
                }
                _ => {
                    let message = format!(
                        "`@key` of `{}` selects `{name}` without the subfields its type `{base_name}` needs",
                        owner.name
                    );
                    self.diags.push(Diagnostic::new(self.loc(pos), message));
                    continue;
                }
            };
            out.push(FieldItem {
                key: name.to_owned(),
                rust: namer.claim(&rust_field_ident(&snake_case(name))),
                ty,
                ref_ty: None,
                docs: Vec::new(),
                deprecated: None,
                default: None,
            });
        }
    }
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Scalar => "scalar",
        Kind::Object => "object type",
        Kind::Interface => "interface",
        Kind::Union => "union",
        Kind::Enum => "enum",
        Kind::InputObject => "input object",
    }
}

/// Tarjan's strongly connected components; returns each node's component
/// id. Recursive: schema graphs are shallow enough.
fn tarjan(edges: &[Vec<(usize, Option<String>)>]) -> Vec<usize> {
    struct State<'a> {
        edges: &'a [Vec<(usize, Option<String>)>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next: usize,
        component: Vec<usize>,
        components: usize,
    }
    fn visit(s: &mut State<'_>, v: usize) {
        s.index[v] = Some(s.next);
        s.low[v] = s.next;
        s.next += 1;
        s.stack.push(v);
        s.on_stack[v] = true;
        for &(w, _) in &s.edges[v] {
            match s.index[w] {
                None => {
                    visit(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on_stack[w] => s.low[v] = s.low[v].min(iw),
                Some(_) => {}
            }
        }
        if Some(s.low[v]) == s.index[v] {
            while let Some(w) = s.stack.pop() {
                s.on_stack[w] = false;
                s.component[w] = s.components;
                if w == v {
                    break;
                }
            }
            s.components += 1;
        }
    }
    let n = edges.len();
    let mut s = State {
        edges,
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next: 0,
        component: vec![0; n],
        components: 0,
    };
    for v in 0..n {
        if s.index[v].is_none() {
            visit(&mut s, v);
        }
    }
    s.component
}

/// The paragraph that says what a field's trait method does: stream an
/// async list's items, subscribe (with or without a per-event step), or
/// resolve the field.
fn method_doc(
    t: &TypeDef,
    f: &model::Field,
    item: Option<&TypeRef>,
    event: Option<&EventMethod>,
    subscription: bool,
) -> String {
    if let Some(item) = item {
        format!(
            "Resolves `{}.{}: {}` as an async list: returns the stream of its items (`{item}`). With `@stream` the first `initialCount` items go in the initial result and each later one in its own payload as the stream produces it; otherwise the stream is collected into the list. An `Err` item ends the list with that field error.",
            t.name, f.name, f.ty
        )
    } else if let Some(e) = event {
        format!(
            "Subscribes to `{}.{}: {}`: returns the stream of its source events (`{}`), each mapped to the field's value by [`{}`](Self::{}) and executed against the subscription's selection set (an `Err` item ends the subscription with that error).",
            t.name, f.name, f.ty, e.ty, e.rust, e.rust
        )
    } else if subscription {
        format!(
            "Subscribes to `{}.{}: {}`: returns the stream of its events, each executed against the subscription's selection set (an `Err` item ends the subscription with that error).",
            t.name, f.name, f.ty
        )
    } else {
        format!("Resolves `{}.{}: {}`.", t.name, f.name, f.ty)
    }
}

/// The boxed `(type, field)` edges of `model`, for tests.
#[cfg(test)]
fn boxed_edges_for_test(
    model: &Model,
    config: &Config,
) -> std::collections::BTreeSet<(String, String)> {
    let mut p = Planner {
        model,
        sources: &[],
        config,
        diags: Vec::new(),
        names: HashMap::new(),
        types: Namer::pascal(),
        fns: Namer::snake(),
        boxed_edges: HashSet::new(),
        boxed_types: HashSet::new(),
        paths: None,
    };
    p.find_boxes();
    p.boxed_edges.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components() {
        // 0 -> 1 -> 2 -> 0, 3 -> 3, 4 -> 0
        let e = |targets: &[usize]| targets.iter().map(|&t| (t, None)).collect::<Vec<_>>();
        let c = tarjan(&[e(&[1]), e(&[2]), e(&[0]), e(&[3]), e(&[0])]);
        assert_eq!(c[0], c[1]);
        assert_eq!(c[1], c[2]);
        assert_ne!(c[3], c[0]);
        assert_ne!(c[4], c[0]);
    }

    /// The recursion marking (`index` / `low` / `on_stack`) never misses a
    /// cycle or merges two: on every directed graph of up to 4 nodes
    /// (self-loops included, 66,066 graphs), two nodes share a component
    /// exactly when each reaches the other, so a containment edge is boxed
    /// exactly when it closes a cycle.
    #[test]
    fn components_are_exactly_the_mutually_reachable_nodes() {
        for n in 1..=4usize {
            for bits in 0u32..(1 << (n * n)) {
                let edges: Vec<Vec<(usize, Option<String>)>> = (0..n)
                    .map(|i| {
                        (0..n)
                            .filter(|j| bits & (1 << (i * n + j)) != 0)
                            .map(|j| (j, None))
                            .collect()
                    })
                    .collect();
                // Reachability in one or more steps (Floyd–Warshall).
                let mut reach = vec![vec![false; n]; n];
                for (i, out) in edges.iter().enumerate() {
                    for (j, _) in out {
                        reach[i][*j] = true;
                    }
                }
                for k in 0..n {
                    for i in 0..n {
                        for j in 0..n {
                            reach[i][j] |= reach[i][k] && reach[k][j];
                        }
                    }
                }
                let c = tarjan(&edges);
                for i in 0..n {
                    for j in 0..n {
                        let mutual = i == j || (reach[i][j] && reach[j][i]);
                        assert_eq!(
                            c[i] == c[j],
                            mutual,
                            "graph {bits:#b} on {n} nodes: {i}, {j}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn suggestions() {
        let names = ["Product", "Warehouse", "Query"];
        assert_eq!(
            did_you_mean("Prodcut", names.into_iter()).as_deref(),
            Some("did you mean `Product`?")
        );
        assert_eq!(did_you_mean("Zebra", names.into_iter()), None);
        assert_eq!(distance("kitten", "sitting"), 3);
    }

    #[test]
    fn boxes_only_by_value_cycles() {
        let (model, d) = Model::build(&[Source {
            name: "t".into(),
            text: "type Query { a: A } type A { b: B, list: [A!]! } type B { a: A! }
                   input F { not: F, and: [F!] }
                   interface N { n: N } type M implements N { n: N }"
                .into(),
            path: None,
        }]);
        assert!(d.is_empty(), "{d:?}");
        let edges = boxed_edges_for_test(&model, &Config::new());
        let edges: Vec<_> = edges.iter().map(|(t, f)| format!("{t}.{f}")).collect();
        assert_eq!(edges, ["A.b", "B.a", "F.not", "M.n"]);
    }
}
