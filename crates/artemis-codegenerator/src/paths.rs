//! How generated code names the runtime items it uses.
//!
//! Generated code imports `artemis_server`'s items by their short names
//! (`Value`, `Error`, `Ctx`, ...) for readability. When a generated type
//! takes one of those names — a GraphQL type called `Value`, `Error` or
//! `Option` — the item is written with its full path instead, so schema
//! names never break the generated code.

use std::cell::Cell;
use std::collections::BTreeSet;

/// A runtime item generated code refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rt {
    Option,
    Vec,
    String,
    Box,
    Result,
    Send,
    Sync,
    Future,
    Pin,
    Arc,
    Value,
    Error,
    Ctx,
    EntityCtx,
    FromValue,
    FromValueRef,
    IntoValue,
    Registration,
    Representation,
    ServerBuilder,
    OrderedMap,
    Codes,
    InputField,
    InputFieldOrElse,
    InputFieldRef,
    InputObject,
    EnumValue,
    UnknownEnumValue,
    EventStream,
}

impl Rt {
    const ALL: [Self; 29] = [
        Self::Option,
        Self::Vec,
        Self::String,
        Self::Box,
        Self::Result,
        Self::Send,
        Self::Sync,
        Self::Future,
        Self::Pin,
        Self::Arc,
        Self::Value,
        Self::Error,
        Self::Ctx,
        Self::EntityCtx,
        Self::FromValue,
        Self::FromValueRef,
        Self::IntoValue,
        Self::Registration,
        Self::Representation,
        Self::ServerBuilder,
        Self::OrderedMap,
        Self::Codes,
        Self::InputField,
        Self::InputFieldOrElse,
        Self::InputFieldRef,
        Self::InputObject,
        Self::EnumValue,
        Self::UnknownEnumValue,
        Self::EventStream,
    ];

    /// The short name, the full path, and whether the short name needs a
    /// `use` (prelude items do not).
    const fn spec(self) -> (&'static str, &'static str, bool) {
        match self {
            Self::Option => ("Option", "::core::option::Option", false),
            Self::Vec => ("Vec", "::std::vec::Vec", false),
            Self::String => ("String", "::std::string::String", false),
            Self::Box => ("Box", "::std::boxed::Box", false),
            Self::Result => ("Result", "::core::result::Result", false),
            Self::Send => ("Send", "::core::marker::Send", false),
            Self::Sync => ("Sync", "::core::marker::Sync", false),
            Self::Future => ("Future", "::std::future::Future", true),
            Self::Pin => ("Pin", "::std::pin::Pin", true),
            Self::Arc => ("Arc", "::std::sync::Arc", true),
            Self::Value => ("Value", "::artemis_server::Value", true),
            Self::Error => ("Error", "::artemis_server::Error", true),
            Self::Ctx => ("Ctx", "::artemis_server::Ctx", true),
            Self::EntityCtx => ("EntityCtx", "::artemis_server::EntityCtx", true),
            Self::FromValue => ("FromValue", "::artemis_server::FromValue", true),
            Self::FromValueRef => ("FromValueRef", "::artemis_server::FromValueRef", true),
            Self::IntoValue => ("IntoValue", "::artemis_server::IntoValue", true),
            Self::Registration => ("Registration", "::artemis_server::Registration", true),
            Self::Representation => ("Representation", "::artemis_server::Representation", true),
            Self::ServerBuilder => ("ServerBuilder", "::artemis_server::ServerBuilder", true),
            Self::OrderedMap => ("OrderedMap", "::artemis_server::OrderedMap", true),
            Self::Codes => ("codes", "::artemis_server::codes", true),
            Self::InputField => ("input_field", "::artemis_server::input_field", true),
            Self::InputFieldOrElse => (
                "input_field_or_else",
                "::artemis_server::input_field_or_else",
                true,
            ),
            Self::InputFieldRef => ("input_field_ref", "::artemis_server::input_field_ref", true),
            Self::InputObject => ("input_object", "::artemis_server::input_object", true),
            Self::EnumValue => ("enum_value", "::artemis_server::enum_value", true),
            Self::UnknownEnumValue => (
                "unknown_enum_value",
                "::artemis_server::unknown_enum_value",
                true,
            ),
            Self::EventStream => ("EventStream", "::artemis_server::EventStream", true),
        }
    }
}

/// Runtime item names for one generated module, recording which ones the
/// code used so only those are imported.
#[derive(Debug)]
pub(crate) struct Paths {
    qualified: Vec<bool>,
    used: Cell<u32>,
}

impl Paths {
    /// Short names unless `taken` (the generated type and function names)
    /// contains them.
    pub(crate) fn new(taken: impl Fn(&str) -> bool) -> Self {
        Self {
            qualified: Rt::ALL.iter().map(|rt| taken(rt.spec().0)).collect(),
            used: Cell::new(0),
        }
    }

    /// The name to write for `rt` (and record that it is used).
    pub(crate) fn get(&self, rt: Rt) -> &'static str {
        let i = rt as usize;
        self.used.set(self.used.get() | (1 << i));
        let (short, full, _) = rt.spec();
        if self.qualified[i] { full } else { short }
    }

    /// The `use` lines for the short names used.
    pub(crate) fn uses(&self) -> Vec<String> {
        let used = self.used.get();
        let mut server = BTreeSet::new();
        let mut std = Vec::new();
        for rt in Rt::ALL {
            let i = rt as usize;
            let (short, full, import) = rt.spec();
            if used & (1 << i) == 0 || !import {
                continue;
            }
            if self.qualified[i] {
                // Conversion traits are used with method syntax, so they
                // must be in scope even when their name is taken.
                if matches!(rt, Rt::FromValue | Rt::FromValueRef | Rt::IntoValue) {
                    std.push(format!("use artemis_server::{short} as _;"));
                }
                continue;
            }
            if let Some(name) = full.strip_prefix("::artemis_server::") {
                server.insert(name);
            } else {
                std.push(format!("use {};", full.trim_start_matches("::")));
            }
        }
        std.sort();
        if !server.is_empty() {
            let items: Vec<_> = server.into_iter().collect();
            std.push(format!("use artemis_server::{{{}}};", items.join(", ")));
        }
        std
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_names_unless_taken_and_only_used_imports() {
        let p = Paths::new(|n| n == "Value" || n == "Option");
        assert_eq!(p.get(Rt::Value), "::artemis_server::Value");
        assert_eq!(p.get(Rt::Option), "::core::option::Option");
        assert_eq!(p.get(Rt::Error), "Error");
        assert_eq!(p.get(Rt::Future), "Future");
        assert_eq!(p.get(Rt::Vec), "Vec");
        assert_eq!(p.get(Rt::Codes), "codes");
        assert_eq!(
            p.uses(),
            [
                "use std::future::Future;",
                "use artemis_server::{Error, codes};"
            ]
        );
    }
}
