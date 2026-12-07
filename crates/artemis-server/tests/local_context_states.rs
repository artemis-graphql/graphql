//! Tests for `WithLocal` nesting consistency (`WithLocal<WithLocal<T>>` vs
//! `WithLocal<Vec<WithLocal<T>>>`) and canonical `WithLocal::with_update`.

use std::future::Future;

use artemis_server::{LocalContextUpdate, OrderedMap, Request, Server, Value, WithLocal};

fn block_on<F: Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(fut)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Org(&'static str);

#[derive(Clone, Debug, PartialEq, Eq)]
struct RowNote(&'static str);

#[test]
fn nested_with_local_matches_list_with_local_precedence_and_clear_semantics() {
    let server = Server::builder()
        .sdl(
            r"
            type Query {
                nestedShadowObj: Node!
                nestedShadowList: [Node!]!
                clearOuterObj: Node!
                clearOuterList: [Node!]!
                clearInnerObj: Node!
                clearInnerList: [Node!]!
            }
            type Node {
                summary: String!
            }
            ",
        )
        // Outer sets Org("outer"), inner sets Org("inner") -> inner wins in BOTH.
        .query("nestedShadowObj", |_ctx| {
            let inner = WithLocal::new(Value::Object(OrderedMap::new()), Org("inner"));
            Ok(WithLocal::new(inner, Org("outer")))
        })
        .query("nestedShadowList", |_ctx| {
            let inner = vec![WithLocal::new(
                Value::Object(OrderedMap::new()),
                Org("inner"),
            )];
            Ok(WithLocal::new(inner, Org("outer")))
        })
        // Outer clears inherited context, inner attaches RowNote("inner") -> inner survives in BOTH.
        .query("clearOuterObj", |_ctx| {
            let inner = WithLocal::new(Value::Object(OrderedMap::new()), RowNote("inner"));
            Ok(WithLocal::clear(inner))
        })
        .query("clearOuterList", |_ctx| {
            let inner = vec![WithLocal::new(
                Value::Object(OrderedMap::new()),
                RowNote("inner"),
            )];
            Ok(WithLocal::clear(inner))
        })
        // Outer sets Org("outer"), inner clears -> cleared in BOTH.
        .query("clearInnerObj", |_ctx| {
            let inner = WithLocal::clear(Value::Object(OrderedMap::new()));
            Ok(WithLocal::new(inner, Org("outer")))
        })
        .query("clearInnerList", |_ctx| {
            let inner = vec![WithLocal::clear(Value::Object(OrderedMap::new()))];
            Ok(WithLocal::new(inner, Org("outer")))
        })
        .resolver("Node", "summary", |ctx| {
            let org = ctx.local::<Org>().map_or("-", |o| o.0);
            let note = ctx.local::<RowNote>().map_or("-", |n| n.0);
            Ok(format!("{org}|{note}"))
        })
        .build()
        .expect("server");

    let req = Request::new(
        "{
            nestedShadowObj { summary }
            nestedShadowList { summary }
            clearOuterObj { summary }
            clearOuterList { summary }
            clearInnerObj { summary }
            clearInnerList { summary }
        }",
    )
    .local(Org("req"));

    let resp = block_on(server.execute(req));
    assert!(resp.errors.is_empty(), "{:?}", resp.errors);
    assert_eq!(
        resp.data.unwrap().to_json_string(),
        concat!(
            r#"{"nestedShadowObj":{"summary":"inner|-"},"#,
            r#""nestedShadowList":[{"summary":"inner|-"}],"#,
            r#""clearOuterObj":{"summary":"-|inner"},"#,
            r#""clearOuterList":[{"summary":"-|inner"}],"#,
            r#""clearInnerObj":{"summary":"-|-"},"#,
            r#""clearInnerList":[{"summary":"-|-"}]}"#
        )
    );
}

#[test]
fn with_local_empty_with_noop_update_stays_none() {
    use artemis_server::IntoResolveOutput;

    let rv = WithLocal::empty(Value::Null)
        .with_update(LocalContextUpdate::ExtendMany(OrderedMap::new()))
        .into_resolve_output();
    assert!(rv.local_context.is_none());
}
