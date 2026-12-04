//! End-to-end integration tests wiring `artemis-core`'s `BatchDispatcher` hook
//! to `artemis-dataloader::LoaderRegistry` + `DataLoader`, plus built-in
//! instrumentation tests (depth, complexity, field timing).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use artemis_core::{
    BatchDispatcher, BoxFuture, ExecutionRequest, FieldError, FieldTimingInstrumentation,
    MaxComplexityInstrumentation, MaxDepthInstrumentation, SchemaBuilder, Value, execute,
};
use artemis_dataloader::{BatchLoader, DataLoader, LoaderRegistry};

/// Thin adapter exposing `artemis_dataloader::LoaderRegistry` as an `artemis_core::BatchDispatcher`.
struct RegistryDispatcher(Arc<LoaderRegistry>);

impl BatchDispatcher for RegistryDispatcher {
    fn has_pending(&self) -> bool {
        self.0.has_pending()
    }

    fn dispatch(&self) -> BoxFuture<'_, usize> {
        Box::pin(self.0.dispatch_all())
    }
}

struct ProfileBatchLoader {
    batch_calls: Arc<AtomicUsize>,
    total_keys: Arc<AtomicUsize>,
}

impl BatchLoader<i64> for ProfileBatchLoader {
    type Value = String;
    type Error = String;

    fn load(
        &self,
        keys: &[i64],
    ) -> impl std::future::Future<Output = Result<HashMap<i64, Self::Value>, Self::Error>> + Send
    {
        self.batch_calls.fetch_add(1, Ordering::SeqCst);
        self.total_keys.fetch_add(keys.len(), Ordering::SeqCst);
        std::future::ready(Ok(keys
            .iter()
            .map(|&id| (id, format!("Bio for user {id}")))
            .collect()))
    }
}

struct OrgBatchLoader {
    batch_calls: Arc<AtomicUsize>,
}

impl BatchLoader<i64> for OrgBatchLoader {
    type Value = String;
    type Error = String;

    fn load(
        &self,
        keys: &[i64],
    ) -> impl std::future::Future<Output = Result<HashMap<i64, Self::Value>, Self::Error>> + Send
    {
        self.batch_calls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(keys
            .iter()
            .map(|&id| (id, format!("Org #{id}")))
            .collect()))
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn executor_batches_nested_dataloader_waves_across_list_fanout() {
    let profile_batches = Arc::new(AtomicUsize::new(0));
    let profile_keys = Arc::new(AtomicUsize::new(0));
    let org_batches = Arc::new(AtomicUsize::new(0));

    let profile_loader = DataLoader::new(ProfileBatchLoader {
        batch_calls: Arc::clone(&profile_batches),
        total_keys: Arc::clone(&profile_keys),
    });
    let org_loader = DataLoader::new(OrgBatchLoader {
        batch_calls: Arc::clone(&org_batches),
    });

    let registry = Arc::new(LoaderRegistry::new().with(profile_loader).with(org_loader));

    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            type Query {
                users: [User!]!
            }
            type User {
                id: Int!
                orgId: Int!
                profile: Profile!
            }
            type Profile {
                bio: String!
                orgName: String!
            }
            ",
        )
        .sync_resolver("Query", "users", |_| {
            // 50 users sharing 5 organizations (tests deduplication + batching across 2 waves)
            let users = (1..=50_i64)
                .map(|id| {
                    Value::object([("id", Value::Int(id)), ("orgId", Value::Int((id % 5) + 1))])
                })
                .collect();
            Ok(Value::List(users))
        })
        .async_resolver("User", "profile", |ctx| {
            let user_id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_i64)
                .unwrap();
            let org_id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("orgId"))
                .and_then(Value::as_i64)
                .unwrap();
            let reg = ctx
                .data_arc::<LoaderRegistry>()
                .expect("LoaderRegistry in RequestData");
            async move {
                let loader = reg.get::<i64, ProfileBatchLoader>().unwrap();
                let bio = loader
                    .load(user_id)
                    .await
                    .map_err(FieldError::new)?
                    .unwrap_or_default();
                Ok(Value::object([
                    ("bio", Value::String(bio)),
                    ("orgId", Value::Int(org_id)),
                ]))
            }
        })
        .async_resolver("Profile", "orgName", |ctx| {
            let org_id = ctx
                .parent
                .as_object()
                .and_then(|o| o.get("orgId"))
                .and_then(Value::as_i64)
                .unwrap();
            let reg = ctx
                .data_arc::<LoaderRegistry>()
                .expect("LoaderRegistry in RequestData");
            async move {
                let loader = reg.get::<i64, OrgBatchLoader>().unwrap();
                let name = loader
                    .load(org_id)
                    .await
                    .map_err(FieldError::new)?
                    .unwrap_or_default();
                Ok(Value::String(name))
            }
        })
        .build()
        .expect("valid schema");

    let dispatcher = Arc::new(RegistryDispatcher(Arc::clone(&registry)));

    let resp = execute(
        &schema,
        ExecutionRequest::new("{ users { id profile { bio orgName } } }")
            .with_data_arc(Arc::clone(&registry))
            .with_dispatcher(dispatcher),
    )
    .await;

    assert!(resp.is_ok(), "unexpected errors: {:?}", resp.errors);

    // Wave 1: all 50 user profiles fetched in ONE batch!
    assert_eq!(profile_batches.load(Ordering::SeqCst), 1);
    assert_eq!(profile_keys.load(Ordering::SeqCst), 50);

    // Wave 2: all 50 profiles' org lookups deduplicated and fetched in ONE batch!
    assert_eq!(org_batches.load(Ordering::SeqCst), 1);

    let data = resp.data.unwrap();
    let users = data
        .as_object()
        .unwrap()
        .get("users")
        .unwrap()
        .as_list()
        .unwrap();
    assert_eq!(users.len(), 50);
    let first_profile = users[0]
        .as_object()
        .unwrap()
        .get("profile")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(
        first_profile.get("bio"),
        Some(&Value::from("Bio for user 1"))
    );
    assert_eq!(first_profile.get("orgName"), Some(&Value::from("Org #2")));
}

#[tokio::test]
async fn instrumentation_enforces_depth_and_complexity_and_records_timings() {
    let schema = SchemaBuilder::new()
        .add_sdl(
            r"
            type Query {
                user: User
                users(first: Int): [User!]!
            }
            type User {
                id: ID!
                friend: User
            }
            ",
        )
        .sync_resolver("Query", "user", |_| {
            Ok(Value::object([
                ("id", Value::from("1")),
                ("friend", Value::object([("id", Value::from("2"))])),
            ]))
        })
        .build()
        .unwrap();

    // Depth 3 exceeds max_depth 2
    let deep_resp = execute(
        &schema,
        ExecutionRequest::new("{ user { friend { id } } }")
            .with_instrumentation(Arc::new(MaxDepthInstrumentation::new(2))),
    )
    .await;
    assert!(deep_resp.data.is_none());
    assert!(
        deep_resp.errors[0]
            .message
            .contains("Query depth 3 exceeds maximum allowed depth of 2")
    );

    // Complexity with list limit arg: 1 (users) + 10 * (1 (id) + 1 (friend) + 1 (id)) = 31 > 20
    let complex_resp = execute(
        &schema,
        ExecutionRequest::new("{ users(first: 10) { id friend { id } } }")
            .with_instrumentation(Arc::new(MaxComplexityInstrumentation::new(20))),
    )
    .await;
    assert!(complex_resp.data.is_none());
    assert!(complex_resp.errors[0].message.contains("Query complexity"));

    // Field timing instrumentation attaches tracing extension and records every resolved field
    let timing = Arc::new(FieldTimingInstrumentation::new(true));
    let timed_resp = execute(
        &schema,
        ExecutionRequest::new("{ user { id friend { id } } }")
            .with_instrumentation(Arc::clone(&timing) as Arc<dyn artemis_core::Instrumentation>),
    )
    .await;
    assert!(timed_resp.is_ok());
    assert_eq!(timing.timings().len(), 4); // user, id, friend, id
    assert!(timed_resp.extensions.contains_key("tracing"));
}
