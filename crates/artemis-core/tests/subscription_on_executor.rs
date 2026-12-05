//! The subscription suites again, with every event forced through the
//! general executor (`SubscriptionPlanProbe::force_dynamic`, applied by
//! `support::subscribe`). Their responses are pinned, so passing both here
//! and in their own targets (where `subscribe` uses the compiled plan for
//! every resolver-free selection) shows the two paths give the pinned
//! responses for every case in them. See `subscription_plan_equivalence.rs`.

// Each included suite declares its own `mod support;`.
#![allow(clippy::duplicate_mod)]

/// Read by `support::subscribe`.
const FORCE_EXECUTOR: bool = true;

#[path = "subscription.rs"]
mod subscription_cases;

#[path = "graphql_subscription.rs"]
mod graphql_subscription_cases;

#[path = "subscription_states.rs"]
mod subscription_states_cases;
