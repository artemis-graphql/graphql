//! The seeded random differential: random schemas (objects, interfaces,
//! unions, enums, a custom scalar with a coercer, nested lists, every
//! nullability), random operations with `@defer` / `@stream` (labels, `if`
//! and `initialCount` as literals and variables), `@skip` / `@include`,
//! aliases, duplicates, named fragments spread more than once, and random
//! data with malformed values, failing sync and async resolvers and async
//! lists (items at random ticks, source errors, late ends).
//!
//! `ARTEMIS_INCR_DIFF_SEED` (default `0x5EEDA27E00000033`) and
//! `ARTEMIS_INCR_DIFF_CASES` (default 600) select the run; a mismatch prints
//! the case seed and a minimised reproduction (selections, directives and
//! data reduced while the difference persists).

#![allow(dead_code, unreachable_pub)]

use std::fmt::Write as _;

use artemis_core::{OrderedMap, Schema, SchemaBuilder, Value};

use super::harness::{Case, Kind, Mode, Taken, UpperCoercer, compare, wire};

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        // splitmix64, so neighbouring seeds give unrelated streams.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Self((z ^ (z >> 31)) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap()
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Base {
    Scalar(&'static str),
    Obj(usize),
    Node,
    Union,
}

#[derive(Clone, Debug)]
struct Ty {
    base: Base,
    item_nn: bool,
    /// `Some((list_nn, nested))`.
    list: Option<(bool, bool)>,
}

impl Ty {
    fn sdl(&self, objects: &[GenObject]) -> String {
        let name = match self.base {
            Base::Scalar(s) => s.to_owned(),
            Base::Obj(i) => objects[i].name.clone(),
            Base::Node => "Node".to_owned(),
            Base::Union => "U".to_owned(),
        };
        let inner = if self.item_nn {
            format!("{name}!")
        } else {
            name
        };
        match self.list {
            None => inner,
            Some((nn, nested)) => {
                let l = if nested {
                    format!("[[{inner}]]")
                } else {
                    format!("[{inner}]")
                };
                if nn { format!("{l}!") } else { l }
            }
        }
    }
    fn composite(&self) -> bool {
        !matches!(self.base, Base::Scalar(_))
    }
}

#[derive(Clone, Debug)]
struct GenField {
    name: String,
    ty: Ty,
    kind: Kind,
}

#[derive(Clone, Debug)]
struct GenObject {
    name: String,
    fields: Vec<GenField>,
    node: bool,
}

const SCALARS: [&str; 7] = ["Int", "Float", "String", "Boolean", "ID", "Upper", "Color"];

pub struct GenSchema {
    objects: Vec<GenObject>,
}

impl GenSchema {
    fn generate(rng: &mut Rng) -> Self {
        let n = 2 + rng.below(3);
        let mut objects: Vec<GenObject> = (0..n)
            .map(|i| GenObject {
                name: if i == 0 {
                    "Query".to_owned()
                } else {
                    format!("O{i}")
                },
                fields: Vec::new(),
                node: i > 0 && i <= 2,
            })
            .collect();
        #[allow(clippy::needless_range_loop)] // `i` names the type too.
        for i in 0..n {
            let count = if i == 0 && rng.chance(25) {
                13 + rng.below(4)
            } else {
                2 + rng.below(7)
            };
            let mut fields = vec![GenField {
                name: "id".to_owned(),
                ty: Ty {
                    base: Base::Scalar("ID"),
                    item_nn: true,
                    list: None,
                },
                kind: Kind::Plain,
            }];
            for f in 0..count {
                let base = match rng.below(10) {
                    0..=4 => Base::Scalar(SCALARS[rng.below(SCALARS.len())]),
                    5..=7 if n > 1 => Base::Obj(1 + rng.below(n - 1)),
                    8 if n > 2 => Base::Node,
                    9 if n > 1 => Base::Union,
                    _ => Base::Scalar("String"),
                };
                let list = rng.chance(35).then(|| (rng.chance(30), rng.chance(8)));
                let ty = Ty {
                    base,
                    item_nn: rng.chance(35),
                    list,
                };
                let kind = match rng.below(10) {
                    _ if list.is_some_and(|(_, nested)| !nested) && rng.chance(20) => {
                        Kind::AsyncList
                    }
                    0 | 1 => Kind::Sync,
                    2 | 3 => Kind::Async,
                    _ => Kind::Plain,
                };
                fields.push(GenField {
                    name: format!("f{f}"),
                    ty,
                    kind,
                });
            }
            objects[i].fields = fields;
        }
        Self { objects }
    }

    fn sdl(&self) -> String {
        let mut out = String::from("enum Color { RED GREEN }\nscalar Upper\n");
        let nodes: Vec<&str> = self
            .objects
            .iter()
            .filter(|o| o.node)
            .map(|o| o.name.as_str())
            .collect();
        let _ = writeln!(out, "interface Node {{ id: ID! }}");
        let members: Vec<&str> = self
            .objects
            .iter()
            .skip(1)
            .map(|o| o.name.as_str())
            .collect();
        if !members.is_empty() {
            let _ = writeln!(out, "union U = {}", members.join(" | "));
        }
        for o in &self.objects {
            let imp = if o.node { " implements Node" } else { "" };
            let _ = write!(out, "type {}{imp} {{", o.name);
            for f in &o.fields {
                let _ = write!(out, "\n  {}: {}", f.name, f.ty.sdl(&self.objects));
                if f.kind != Kind::Plain {
                    let _ = write!(out, " # {:?}", f.kind);
                }
            }
            out.push_str("\n}\n");
        }
        let _ = nodes;
        out
    }

    fn build(&self) -> Schema {
        let mut b = SchemaBuilder::new()
            .add_sdl(&self.sdl())
            .incremental_delivery(true)
            .scalar_coercer("Upper", UpperCoercer);
        for o in &self.objects {
            for f in &o.fields {
                b = wire(b, &o.name, &f.name, f.kind);
            }
        }
        b.build()
            .unwrap_or_else(|e| panic!("generated schema: {e:?}\n{}", self.sdl()))
    }

    fn possible(&self, base: Base) -> Vec<usize> {
        match base {
            Base::Obj(i) => vec![i],
            Base::Node => (0..self.objects.len())
                .filter(|i| self.objects[*i].node)
                .collect(),
            Base::Union => (1..self.objects.len()).collect(),
            Base::Scalar(_) => Vec::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Sel {
    Field {
        alias: Option<String>,
        name: String,
        dirs: String,
        sub: Vec<Sel>,
    },
    Inline {
        cond: Option<String>,
        dirs: String,
        sub: Vec<Sel>,
    },
    Spread {
        frag: usize,
        dirs: String,
    },
}

#[derive(Clone, Debug)]
struct Frag {
    name: String,
    on: String,
    sub: Vec<Sel>,
}

#[derive(Clone, Debug)]
struct Op {
    sel: Vec<Sel>,
    frags: Vec<Frag>,
}

struct QueryGen<'s> {
    schema: &'s GenSchema,
    labels: usize,
    aliases: usize,
    frags: Vec<Frag>,
}

impl QueryGen<'_> {
    #[allow(clippy::unused_self)] // a method like the other generators.
    fn cond(&mut self, rng: &mut Rng) -> String {
        match rng.below(8) {
            0 => ", if: $yes".to_owned(),
            1 => ", if: $no".to_owned(),
            2 => ", if: false".to_owned(),
            3 => ", if: true".to_owned(),
            _ => String::new(),
        }
    }

    fn label(&mut self, rng: &mut Rng) -> String {
        if rng.chance(40) {
            self.labels += 1;
            format!(", label: \"L{}\"", self.labels)
        } else {
            String::new()
        }
    }

    fn defer(&mut self, rng: &mut Rng) -> String {
        if !rng.chance(30) {
            return if rng.chance(5) {
                " @include(if: $yes)".to_owned()
            } else if rng.chance(4) {
                " @skip(if: $no)".to_owned()
            } else {
                String::new()
            };
        }
        let args = format!("{}{}", self.label(rng), self.cond(rng));
        if args.is_empty() {
            " @defer".to_owned()
        } else {
            format!(" @defer({})", &args[2..])
        }
    }

    fn stream(&mut self, rng: &mut Rng) -> String {
        if !rng.chance(40) {
            return String::new();
        }
        let count = match rng.below(6) {
            0 => ", initialCount: $cnt".to_owned(),
            1 => String::new(),
            k => format!(", initialCount: {}", k - 2),
        };
        let args = format!("{count}{}{}", self.label(rng), self.cond(rng));
        if args.is_empty() {
            " @stream".to_owned()
        } else {
            format!(" @stream({})", &args[2..])
        }
    }

    fn selection(&mut self, rng: &mut Rng, obj: usize, depth: usize) -> Vec<Sel> {
        self.selection_in(rng, obj, depth, None)
    }

    /// `prefix`: inside a type condition of an abstract selection, every
    /// field is aliased with its type's name so members never conflict.
    fn selection_in(
        &mut self,
        rng: &mut Rng,
        obj: usize,
        depth: usize,
        prefix: Option<&str>,
    ) -> Vec<Sel> {
        let fields = &self.schema.objects[obj].fields;
        let many = obj == 0 && fields.len() > 12 && rng.chance(40);
        let count = if many {
            12 + rng.below(5)
        } else {
            1 + rng.below(4)
        };
        let mut out = Vec::new();
        for _ in 0..count {
            match rng.below(12) {
                0 if depth < 4 => {
                    let cond = match rng.below(3) {
                        0 => None,
                        _ => Some(self.schema.objects[obj].name.clone()),
                    };
                    let dirs = self.defer(rng);
                    let sub = self.selection_in(rng, obj, depth + 1, prefix);
                    out.push(Sel::Inline { cond, dirs, sub });
                }
                1 if depth < 4 && prefix.is_none() => {
                    let on = self.schema.objects[obj].name.clone();
                    let existing: Vec<usize> = (0..self.frags.len())
                        .filter(|i| self.frags[*i].on == on)
                        .collect();
                    let frag = if !existing.is_empty() && rng.chance(60) {
                        existing[rng.below(existing.len())]
                    } else {
                        let idx = self.frags.len();
                        self.frags.push(Frag {
                            name: format!("F{idx}"),
                            on,
                            sub: Vec::new(),
                        });
                        let sub = self.selection(rng, obj, depth + 1);
                        self.frags[idx].sub = sub;
                        idx
                    };
                    let dirs = self.defer(rng);
                    out.push(Sel::Spread { frag, dirs });
                }
                2 => out.push(Sel::Field {
                    alias: None,
                    name: "__typename".to_owned(),
                    dirs: String::new(),
                    sub: Vec::new(),
                }),
                _ => {
                    let f = &fields[rng.below(fields.len())];
                    let name = f.name.clone();
                    let ty = f.ty.clone();
                    let mut dirs = if ty.list.is_some() {
                        self.stream(rng)
                    } else {
                        String::new()
                    };
                    // A streamed field gets its own response name (fields
                    // merged with differing `@stream`s are invalid).
                    let alias = if let Some(p) = prefix {
                        self.aliases += 1;
                        Some(format!("{p}_{name}{}", self.aliases))
                    } else {
                        (rng.chance(12) || !dirs.is_empty()).then(|| {
                            self.aliases += 1;
                            format!("a{}", self.aliases)
                        })
                    };
                    if rng.chance(4) {
                        dirs.push_str(" @skip(if: $no)");
                    }
                    let sub = if ty.composite() {
                        if depth >= 4 {
                            vec![Sel::Field {
                                alias: None,
                                name: "__typename".to_owned(),
                                dirs: String::new(),
                                sub: Vec::new(),
                            }]
                        } else {
                            self.composite(rng, ty.base, depth + 1)
                        }
                    } else {
                        Vec::new()
                    };
                    let field = Sel::Field {
                        alias,
                        name,
                        dirs,
                        sub,
                    };
                    let mut text = String::new();
                    render_sels(&mut text, std::slice::from_ref(&field), &self.frags);
                    if rng.chance(10) && !text.contains("label:") {
                        out.push(field.clone());
                    }
                    out.push(field);
                }
            }
        }
        out
    }

    fn composite(&mut self, rng: &mut Rng, base: Base, depth: usize) -> Vec<Sel> {
        match base {
            Base::Obj(i) => self.selection(rng, i, depth),
            Base::Node | Base::Union => {
                let mut sub = vec![Sel::Field {
                    alias: None,
                    name: "__typename".to_owned(),
                    dirs: String::new(),
                    sub: Vec::new(),
                }];
                if base == Base::Node && rng.chance(50) {
                    sub.push(Sel::Inline {
                        cond: Some("Node".to_owned()),
                        dirs: self.defer(rng),
                        sub: vec![Sel::Field {
                            alias: None,
                            name: "id".to_owned(),
                            dirs: String::new(),
                            sub: Vec::new(),
                        }],
                    });
                }
                for i in self.schema.possible(base) {
                    if rng.chance(60) {
                        let dirs = self.defer(rng);
                        let name = self.schema.objects[i].name.clone();
                        let inner = self.selection_in(rng, i, depth + 1, Some(&name));
                        sub.push(Sel::Inline {
                            cond: Some(name),
                            dirs,
                            sub: inner,
                        });
                    }
                }
                sub
            }
            Base::Scalar(_) => Vec::new(),
        }
    }
}

fn render_sels(out: &mut String, sels: &[Sel], frags: &[Frag]) {
    out.push_str(" {");
    for s in sels {
        match s {
            Sel::Field {
                alias,
                name,
                dirs,
                sub,
            } => {
                out.push(' ');
                if let Some(a) = alias {
                    let _ = write!(out, "{a}: ");
                }
                out.push_str(name);
                out.push_str(dirs);
                if !sub.is_empty() {
                    render_sels(out, sub, frags);
                }
            }
            Sel::Inline { cond, dirs, sub } => {
                out.push_str(" ...");
                if let Some(c) = cond {
                    let _ = write!(out, " on {c}");
                }
                out.push_str(dirs);
                render_sels(out, sub, frags);
            }
            Sel::Spread { frag, dirs } => {
                let _ = write!(out, " ...{}{dirs}", frags[*frag].name);
            }
        }
    }
    out.push_str(" }");
}

impl Op {
    fn render(&self) -> String {
        let mut body = String::new();
        render_sels(&mut body, &self.sel, &self.frags);
        let mut frags = String::new();
        // Only fragments still spread somewhere (shrinking removes spreads).
        for (i, f) in self.frags.iter().enumerate() {
            if self.spreads(i) {
                let _ = write!(frags, "\nfragment {} on {}", f.name, f.on);
                render_sels(&mut frags, &f.sub, &self.frags);
            }
        }
        let all = format!("{body}{frags}");
        let mut vars = Vec::new();
        for (v, t) in [("yes", "Boolean!"), ("no", "Boolean!"), ("cnt", "Int!")] {
            if all.contains(&format!("${v}")) {
                vars.push(format!("${v}: {t}"));
            }
        }
        let head = if vars.is_empty() {
            "query Q".to_owned()
        } else {
            format!("query Q({})", vars.join(", "))
        };
        format!("{head}{body}{frags}")
    }

    fn spreads(&self, frag: usize) -> bool {
        fn walk(sels: &[Sel], frag: usize, frags: &[Frag], seen: &mut Vec<usize>) -> bool {
            sels.iter().any(|s| match s {
                Sel::Field { sub, .. } | Sel::Inline { sub, .. } => walk(sub, frag, frags, seen),
                Sel::Spread { frag: f, .. } => {
                    if *f == frag {
                        return true;
                    }
                    if seen.contains(f) {
                        return false;
                    }
                    seen.push(*f);
                    walk(&frags[*f].sub, frag, frags, seen)
                }
            })
        }
        walk(&self.sel, frag, &self.frags, &mut Vec::new())
    }
}

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

fn scalar(rng: &mut Rng, name: &str) -> Value {
    if rng.chance(5) {
        return malformed(rng);
    }
    match name {
        "Int" => match rng.below(10) {
            0 => Value::Int(i64::from(i32::MAX) + 1),
            1 => Value::Float(2.5),
            _ => Value::Int(i64::try_from(rng.below(100)).unwrap()),
        },
        "Float" => match rng.below(6) {
            0 => Value::Int(3),
            1 => Value::Float(f64::NAN),
            _ => Value::Float(1.25),
        },
        "Boolean" => Value::Boolean(rng.chance(50)),
        "ID" => {
            if rng.chance(50) {
                Value::Int(7)
            } else {
                Value::from("id")
            }
        }
        "Upper" => {
            if rng.chance(85) {
                Value::from("up")
            } else {
                Value::Int(1)
            }
        }
        "Color" => Value::from(["RED", "GREEN", "BLUE"][rng.below(3)]),
        _ => Value::from(format!("s{}", rng.below(10))),
    }
}

fn malformed(rng: &mut Rng) -> Value {
    match rng.below(5) {
        0 => Value::from("text"),
        1 => Value::Boolean(true),
        2 => Value::List(vec![Value::Int(1)]),
        3 => Value::from_json(r#"{"x": 1}"#).unwrap(),
        _ => Value::Float(0.5),
    }
}

struct DataGen<'s> {
    schema: &'s GenSchema,
}

impl DataGen<'_> {
    fn object(&self, rng: &mut Rng, i: usize, depth: usize, typename: bool) -> Value {
        let o = &self.schema.objects[i];
        let mut map = OrderedMap::new();
        if typename {
            let name = if rng.chance(4) {
                "Bogus".to_owned()
            } else {
                o.name.clone()
            };
            map.insert("__typename".to_owned(), Value::from(name));
        }
        for f in &o.fields {
            if rng.chance(3) {
                continue; // missing key
            }
            let v = self.field(rng, f, depth);
            map.insert(f.name.clone(), v);
        }
        Value::Object(map)
    }

    fn field(&self, rng: &mut Rng, f: &GenField, depth: usize) -> Value {
        match f.kind {
            Kind::Plain => self.value(rng, &f.ty, depth),
            Kind::Sync => {
                if rng.chance(12) {
                    err(rng)
                } else {
                    self.value(rng, &f.ty, depth)
                }
            }
            Kind::Async => {
                let inner = if rng.chance(12) {
                    err(rng)
                } else {
                    self.value(rng, &f.ty, depth)
                };
                at(rng, inner)
            }
            Kind::AsyncList => {
                if rng.chance(5) {
                    return err(rng);
                }
                let item_ty = Ty {
                    list: None,
                    ..f.ty.clone()
                };
                let n = rng.below(5);
                let mut items = Vec::new();
                for _ in 0..n {
                    let item = if rng.chance(8) {
                        err(rng)
                    } else {
                        self.value(rng, &item_ty, depth)
                    };
                    items.push(if rng.chance(50) { at(rng, item) } else { item });
                }
                if rng.chance(25) {
                    let mut map = OrderedMap::new();
                    map.insert("$list".to_owned(), Value::List(items));
                    map.insert(
                        "$end".to_owned(),
                        Value::Int(i64::try_from(rng.below(5)).unwrap()),
                    );
                    Value::Object(map)
                } else {
                    Value::List(items)
                }
            }
        }
    }

    fn value(&self, rng: &mut Rng, ty: &Ty, depth: usize) -> Value {
        if rng.chance(8) || depth > 4 {
            return Value::Null;
        }
        if let Some((_, nested)) = ty.list {
            if rng.chance(4) {
                return malformed(rng);
            }
            let item = Ty {
                list: None,
                ..ty.clone()
            };
            let n = rng.below(5);
            return Value::List(
                (0..n)
                    .map(|_| {
                        if nested {
                            Value::List(
                                (0..rng.below(3))
                                    .map(|_| self.value(rng, &item, depth + 1))
                                    .collect(),
                            )
                        } else {
                            self.value(rng, &item, depth + 1)
                        }
                    })
                    .collect(),
            );
        }
        match ty.base {
            Base::Scalar(s) => scalar(rng, s),
            Base::Obj(i) => {
                if rng.chance(4) {
                    return malformed(rng);
                }
                {
                    let t = rng.chance(30);
                    self.object(rng, i, depth + 1, t)
                }
            }
            Base::Node | Base::Union => {
                let possible = self.schema.possible(ty.base);
                if possible.is_empty() {
                    return Value::Null;
                }
                let i = possible[rng.below(possible.len())];
                let t = !rng.chance(5);
                self.object(rng, i, depth + 1, t)
            }
        }
    }
}

fn err(rng: &mut Rng) -> Value {
    let msg = format!("boom{}", rng.below(5));
    if rng.chance(30) {
        Value::from_json(&format!(r#"{{"$err": "{msg}", "$ext": {}}}"#, rng.below(9))).unwrap()
    } else {
        Value::from_json(&format!(r#"{{"$err": "{msg}"}}"#)).unwrap()
    }
}

fn at(rng: &mut Rng, v: Value) -> Value {
    let mut map = OrderedMap::new();
    map.insert(
        "$at".to_owned(),
        Value::Int(i64::try_from(rng.below(4)).unwrap()),
    );
    map.insert("$v".to_owned(), v);
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// Cases, shrinking, the test
// ---------------------------------------------------------------------------

pub struct RandomCase {
    schema: GenSchema,
    op: Op,
    root: Value,
    vars: OrderedMap<String, Value>,
    stop: Option<usize>,
}

fn random_case(seed: u64) -> RandomCase {
    let mut rng = Rng::new(seed);
    let schema = GenSchema::generate(&mut rng);
    let mut qg = QueryGen {
        schema: &schema,
        labels: 0,
        aliases: 0,
        frags: Vec::new(),
    };
    let sel = qg.selection(&mut rng, 0, 0);
    let frags = std::mem::take(&mut qg.frags);
    let op = Op { sel, frags };
    let root = DataGen { schema: &schema }.object(&mut rng, 0, 0, false);
    let mut vars = OrderedMap::new();
    vars.insert("yes".to_owned(), Value::Boolean(true));
    vars.insert("no".to_owned(), Value::Boolean(false));
    vars.insert(
        "cnt".to_owned(),
        Value::Int(i64::try_from(rng.below(3)).unwrap()),
    );
    let stop = rng.chance(20).then(|| 1 + rng.below(3));
    RandomCase {
        schema,
        op,
        root,
        vars,
        stop,
    }
}

impl RandomCase {
    fn case(&self, op: &Op, root: &Value) -> Case {
        let mut c = Case::new(&op.render(), "{}");
        c.root = root.clone();
        for (k, v) in &self.vars {
            if c.query.contains(&format!("${k}")) {
                c = c.var(k, v.clone());
            }
        }
        c
    }

    fn differs(&self, schema: &Schema, op: &Op, root: &Value) -> Option<String> {
        let c = self.case(op, root);
        for mode in [Mode::Eager, Mode::Lazy] {
            for stop in [None, self.stop] {
                if let Err(d) = compare(schema, &c, mode, stop) {
                    return Some(format!("{mode:?}, stop after {stop:?}:\n{d}"));
                }
            }
        }
        None
    }
}

fn remove_one(sels: &[Sel]) -> Vec<Vec<Sel>> {
    let mut out = Vec::new();
    for i in 0..sels.len() {
        let mut v = sels.to_vec();
        v.remove(i);
        out.push(v);
    }
    for i in 0..sels.len() {
        let variants: Vec<Sel> = match &sels[i] {
            Sel::Field {
                alias,
                name,
                dirs,
                sub,
            } => {
                let mut v: Vec<Sel> = remove_one(sub)
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(|s| Sel::Field {
                        alias: alias.clone(),
                        name: name.clone(),
                        dirs: dirs.clone(),
                        sub: s,
                    })
                    .collect();
                if !dirs.is_empty() {
                    v.push(Sel::Field {
                        alias: alias.clone(),
                        name: name.clone(),
                        dirs: String::new(),
                        sub: sub.clone(),
                    });
                }
                v
            }
            Sel::Inline { cond, dirs, sub } => {
                let mut v: Vec<Sel> = remove_one(sub)
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(|s| Sel::Inline {
                        cond: cond.clone(),
                        dirs: dirs.clone(),
                        sub: s,
                    })
                    .collect();
                if !dirs.is_empty() {
                    v.push(Sel::Inline {
                        cond: cond.clone(),
                        dirs: String::new(),
                        sub: sub.clone(),
                    });
                }
                v
            }
            Sel::Spread { frag, dirs } => {
                if dirs.is_empty() {
                    Vec::new()
                } else {
                    vec![Sel::Spread {
                        frag: *frag,
                        dirs: String::new(),
                    }]
                }
            }
        };
        for var in variants {
            let mut v = sels.to_vec();
            v[i] = var;
            out.push(v);
        }
    }
    out
}

fn op_reductions(op: &Op) -> Vec<Op> {
    let mut out: Vec<Op> = remove_one(&op.sel)
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|sel| Op {
            sel,
            frags: op.frags.clone(),
        })
        .collect();
    for (i, f) in op.frags.iter().enumerate() {
        for sub in remove_one(&f.sub).into_iter().filter(|s| !s.is_empty()) {
            let mut frags = op.frags.clone();
            frags[i].sub = sub;
            out.push(Op {
                sel: op.sel.clone(),
                frags,
            });
        }
    }
    out
}

fn value_reductions(v: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    match v {
        Value::Object(map) => {
            for (k, _) in map {
                let mut m = map.clone();
                m.shift_remove(k);
                out.push(Value::Object(m));
            }
            for (k, child) in map {
                for r in value_reductions(child) {
                    let mut m = map.clone();
                    m.insert(k.clone(), r);
                    out.push(Value::Object(m));
                }
            }
        }
        Value::List(items) => {
            for i in 0..items.len() {
                let mut l = items.clone();
                l.remove(i);
                out.push(Value::List(l));
            }
            for (i, child) in items.iter().enumerate() {
                for r in value_reductions(child) {
                    let mut l = items.clone();
                    l[i] = r;
                    out.push(Value::List(l));
                }
            }
        }
        _ => {}
    }
    out
}

fn shrink(case: &RandomCase, schema: &Schema) -> (Op, Value, String) {
    let mut op = case.op.clone();
    let mut root = case.root.clone();
    let mut diff = case.differs(schema, &op, &root).expect("differs");
    let mut budget = 1500;
    'outer: loop {
        for cand in op_reductions(&op) {
            budget -= 1;
            if budget == 0 {
                break 'outer;
            }
            if let Some(d) = case.differs(schema, &cand, &root) {
                op = cand;
                diff = d;
                continue 'outer;
            }
        }
        for cand in value_reductions(&root) {
            budget -= 1;
            if budget == 0 {
                break 'outer;
            }
            if let Some(d) = case.differs(schema, &op, &cand) {
                root = cand;
                diff = d;
                continue 'outer;
            }
        }
        break;
    }
    (op, root, diff)
}

fn env_u64(name: &str) -> Option<u64> {
    let raw = std::env::var(name).ok()?;
    let raw = raw.trim();
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else {
        raw.parse().ok()
    }
}

#[test]
fn randomised_differential() {
    let seed = env_u64("ARTEMIS_INCR_DIFF_SEED").unwrap_or(0x5EED_A27E_0000_0033);
    let cases = env_u64("ARTEMIS_INCR_DIFF_CASES").unwrap_or(600);
    let mut taken = Taken::default();
    let mut eligible = 0u64;
    let mut incremental = 0u64;
    let mut request_errors = 0u64;
    for i in 0..cases {
        let case_seed = seed.wrapping_add(i);
        let case = random_case(case_seed);
        let schema = case.schema.build();
        if std::env::var_os("ARTEMIS_INCR_DIFF_TRACE").is_some() {
            eprintln!("case {case_seed:#x}: {}", case.op.render());
            eprintln!(
                "SDL: {}\nroot: {}\nvars: {:?}",
                case.schema.sdl(),
                case.root.to_json_string(),
                case.vars
            );
        }
        if let Some(diff) = case.differs(&schema, &case.op, &case.root) {
            eprintln!("mismatch at {case_seed:#x}, shrinking:\n{diff}");
            let hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(|_| {}));
            let (op, root, diff_min) = shrink(&case, &schema);
            std::panic::set_hook(hook);
            panic!(
                "random differential mismatch: ARTEMIS_INCR_DIFF_SEED={case_seed:#x} ARTEMIS_INCR_DIFF_CASES=1\n\
                 first difference:\n{diff}\n\
                 minimised reproduction:\nSDL:\n{}\nquery: {}\nvariables: {:?}\nroot: {}\n{diff_min}",
                case.schema.sdl(),
                case.case(&op, &root).query,
                case.case(&op, &root).variables,
                root.to_json_string(),
            );
        }
        let c = case.case(&case.op, &case.root);
        let (trace, probe) = super::harness::run(&schema, &c, false, Mode::Eager, None);
        let t = Taken::of(&probe);
        if t.any() {
            eligible += 1;
        }
        match &trace.payloads {
            Ok(p) if p.len() > 1 => incremental += 1,
            Err(e) => {
                request_errors += 1;
                if std::env::var_os("ARTEMIS_INCR_DIFF_VERBOSE").is_some() {
                    eprintln!(
                        "{case_seed:#x}: {}\n  {}",
                        c.query,
                        e.lines().next().unwrap_or("")
                    );
                }
            }
            _ => {}
        }
        taken.add(t);
    }
    eprintln!(
        "incremental random differential: seed {seed:#x}, {cases} cases, {incremental} incremental, \
         {request_errors} request errors, \
         {eligible} took a fast path; fast paths taken (eager runs): {:?}",
        super::harness::ALL_PATHS
            .iter()
            .zip(taken.0)
            .collect::<Vec<_>>()
    );
    assert!(
        cases < 50 || eligible > cases / 4,
        "too few cases exercised a fast path"
    );
}

/// Differential test across all four object representations:
/// - mode 0: JSON-decoded `Linear` root, resolvers clone from root
/// - mode 1: shared `Value::object` (`SharedSlice`) root, resolvers clone from root
/// - mode 2: shared `Value::object` root, resolvers rebuild fresh unique `Value::object`s
/// - mode 3: `Linear` root, resolvers rebuild fresh unique `Value::object`s
///
/// Compares both plain `execute` and incremental `Eager`/`Lazy` runs, including
/// `data` and `errors` in exact order.
#[test]
fn object_shape_differential() {
    let seed = env_u64("ARTEMIS_SHAPE_DIFF_SEED").unwrap_or(0xABCD_0000);
    let cases = env_u64("ARTEMIS_SHAPE_DIFF_CASES").unwrap_or(200);
    let mut mismatches = 0u64;
    for i in 0..cases {
        let case_seed = seed.wrapping_add(i);
        let case = random_case(case_seed);
        let schema = case.schema.build();
        let mut base: Option<String> = None;
        for mode in 0u8..=3 {
            let reshape_root = mode == 1 || mode == 2;
            let reshape_outputs = mode == 2 || mode == 3;
            let root = if reshape_root {
                super::harness::reshape(&case.root)
            } else {
                case.root.clone()
            };
            let c = case.case(&case.op, &root);
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut out = String::new();
                let world = super::harness::World::with_reshape(reshape_outputs);
                world.release_all();
                let resp = super::harness::block_on(
                    artemis_core::execute(&schema, c.request(&world)),
                    &world,
                );
                let _ = writeln!(out, "EXEC {}", super::harness::render(&resp));
                for m in [Mode::Eager, Mode::Lazy] {
                    let (trace, _) =
                        super::harness::run_shaped(&schema, &c, false, m, None, reshape_outputs);
                    let _ = writeln!(out, "INCR {m:?} {:?} calls={}", trace.payloads, trace.calls);
                }
                out
            }))
            .unwrap_or_else(|p| {
                format!(
                    "PANIC {}",
                    p.downcast_ref::<String>()
                        .cloned()
                        .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                        .unwrap_or_default()
                )
            });
            match &base {
                None => base = Some(out),
                Some(b) => {
                    if *b != out {
                        mismatches += 1;
                        if mismatches <= 5 {
                            eprintln!(
                                "SHAPE MISMATCH seed {case_seed:#x} mode {mode}\nSDL:\n{}\nquery: {}\nvars: {:?}\nroot: {}\n--- mode0:\n{b}\n--- mode{mode}:\n{out}",
                                case.schema.sdl(),
                                c.query,
                                c.variables,
                                case.root.to_json_string()
                            );
                        }
                    }
                }
            }
        }
    }
    assert_eq!(mismatches, 0, "{mismatches} object-shape mismatches");
}
