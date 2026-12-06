//! PR #47 stored a [`Rep`]'s fields in an `OrderedMap` instead of PR #46's
//! list of pairs. This suite compares the two ([`reference`], a test-only
//! copy) on everything a test can observe: the representation sent on the
//! wire (`into_value`, its JSON and key order), `Debug`, and `==`, with
//! repeated keys (`__typename` too), nested representations, and keys in
//! any order.

use super::*;
use crate::test_support::{Rng, gen_value, settings};

/// PR #46's `Rep` (`origin/stack/36-test-implicit-states`,
/// `src/federation.rs`).
mod reference {
    use artemis_core::Value;

    #[derive(Debug, Clone, PartialEq)]
    pub(super) struct Rep {
        pub(super) fields: Vec<(String, Value)>,
    }

    impl Rep {
        pub(super) fn new(typename: &str) -> Self {
            Self {
                fields: vec![("__typename".to_owned(), Value::from(typename))],
            }
        }

        pub(super) fn field(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
            self.fields.push((name.into(), value.into()));
            self
        }

        pub(super) fn into_value(self) -> Value {
            Value::object(self.fields)
        }
    }
}

type Fields = Vec<(&'static str, Value)>;

fn build(typename: &str, fields: &Fields) -> (Rep, reference::Rep) {
    let mut new = Rep::new(typename);
    let mut old = reference::Rep::new(typename);
    for (k, v) in fields {
        new = new.field(*k, v.clone());
        old = old.field(*k, v.clone());
    }
    (new, old)
}

/// The first difference: on the wire, in `Debug` (with the type name
/// spelled the same), and in `==` against `other`.
fn difference(typename: &str, fields: &Fields, other: &Fields) -> Option<String> {
    let (new, old) = build(typename, fields);
    let (new_other, old_other) = build(typename, other);
    let (a, b) = (new.clone().into_value(), old.clone().into_value());
    if a != b || a.to_json_string() != b.to_json_string() {
        return Some(format!(
            "into_value: {}\n  PR #46: {}",
            a.to_json_string(),
            b.to_json_string()
        ));
    }
    if Value::from(new.clone()) != a {
        return Some("From<Rep> for Value differs from into_value".to_owned());
    }
    let (da, db) = (format!("{new:?}"), format!("{old:?}"));
    if da != db {
        return Some(format!("Debug: {da}\n  PR #46: {db}"));
    }
    let (ea, eb) = (new == new_other, old == old_other);
    if ea != eb {
        return Some(format!("==: {ea}, PR #46: {eb} (against {other:?})"));
    }
    None
}

#[test]
fn representations_are_observed_as_pr46_built_them() {
    let nested = Value::from_json(r#"{"id":"1","owner":{"__typename":"User","id":"u"}}"#).unwrap();
    let cases: Vec<(Fields, Fields)> = vec![
        (vec![], vec![]),
        (
            vec![("sku", Value::from("a"))],
            vec![("sku", Value::from("a"))],
        ),
        (
            vec![("sku", Value::from("a"))],
            vec![("sku", Value::from("b"))],
        ),
        (
            vec![("a", Value::from(1)), ("b", Value::from(2))],
            vec![("b", Value::from(2)), ("a", Value::from(1))],
        ),
        (vec![("key", nested.clone())], vec![("key", nested)]),
        (vec![("n", Value::from(1))], vec![("n", Value::from(1.0))]),
        // Repeated keys.
        (
            vec![("sku", Value::from("a")), ("sku", Value::from("b"))],
            vec![("sku", Value::from("b"))],
        ),
        (
            vec![("sku", Value::from("a")), ("sku", Value::from("a"))],
            vec![("sku", Value::from("a"))],
        ),
        (vec![("__typename", Value::from("Other"))], vec![]),
        (
            vec![
                ("a", Value::from(1)),
                ("b", Value::from(2)),
                ("a", Value::from(3)),
            ],
            vec![("a", Value::from(3)), ("b", Value::from(2))],
        ),
    ];
    for (fields, other) in &cases {
        assert_eq!(difference("Product", fields, other), None, "{fields:?}");
    }
}

#[test]
fn random_representations_are_observed_as_pr46_built_them() {
    let (seed, cases) = settings();
    for case in 0..cases {
        let mut rng = Rng::for_case(seed, "rep", case);
        let gen_fields = |rng: &mut Rng| -> Fields {
            (0..rng.below(4))
                .map(|_| {
                    let k = *rng.pick(&["id", "sku", "__typename", "upc"]);
                    let v = Value::from_json(&gen_value(rng, 2)).unwrap_or(Value::Null);
                    (k, v)
                })
                .collect()
        };
        let fields = gen_fields(&mut rng);
        let other = if rng.chance(50) {
            fields.clone()
        } else {
            gen_fields(&mut rng)
        };
        if let Some(d) = difference("T", &fields, &other) {
            panic!("seed {seed:#x} case {case}: {d}\n  fields: {fields:?}");
        }
    }
}
