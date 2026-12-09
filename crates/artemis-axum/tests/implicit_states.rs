//! Regression tests for the bugs the request-lifecycle models found
//! (`spec/asis/HttpRequestAsIs.tla`, `spec/asis/NegotiationAsIs.tla`), one
//! per violated property; each failed before the lifecycle was made explicit
//! (`src/lifecycle.rs`, `spec/HttpRequest.tla`, `spec/Negotiation.tla`). See
//! `spec/README.md`. "§" is the GraphQL-over-HTTP draft.

mod common;

use axum::body::Body;
use common::{GQL, JSON, enc, get, post, send, service};
use http::{Method, Request, StatusCode};

/// H-1 (`RequestErrorIsNot2xx`): a request error (no `data`) under
/// `application/json`, or without `Accept`, was `200 OK`. §5.4: "If the
/// GraphQL result does not contain the data entry ... the server MUST reply
/// with an appropriate 4xx or 5xx status code", whatever the media type.
#[tokio::test]
async fn h1_legacy_request_errors_are_4xx() {
    for accept in [Some("application/json"), None] {
        for body in [
            r#"{"query":"{ nope }"}"#,
            r#"{"query":"{ hello "}"#,
            r#"{"query":"mutation($by: Int!) { incr(by: $by) }"}"#,
        ] {
            let r = send(service(), post(body, accept)).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{accept:?} {body}");
            assert!(r.data().is_none());
        }
        let r = send(
            service(),
            get(&format!("query={}", enc("{ nope }")), accept),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{accept:?}");
    }
    // A response with `data` is still 200 in application/json.
    let r = send(
        service(),
        post(r#"{"query":"{ hello }"}"#, Some("application/json")),
    )
    .await;
    assert_eq!((r.status, r.content_type()), (StatusCode::OK, JSON));
}

/// H-2 (`Non2xxIsGraphQLResponseJson`): a legacy client's non-2xx GraphQL
/// responses (request errors and rejections) were labelled
/// `application/json`. §5.1: such a request "SHOULD be performed ... as if
/// the request had specified Accept: application/graphql-response+json,
/// except any response that produces a 2xx status code should replace the
/// Content-Type header with Content-Type: application/json".
#[tokio::test]
async fn h2_legacy_non_2xx_is_graphql_response_json() {
    for accept in [Some("application/json"), None] {
        let malformed = send(service(), post("{", accept)).await;
        let unsupported = send(
            service(),
            Request::post("/graphql")
                .header("content-type", "text/plain")
                .body(Body::from("{ hello }"))
                .unwrap(),
        )
        .await;
        let invalid = send(service(), post(r#"{"query":"{ nope }"}"#, accept)).await;
        let mutation_over_get = send(
            service(),
            get(
                &format!("query={}", enc("mutation { incr(by: 1) }")),
                accept,
            ),
        )
        .await;
        for (r, status) in [
            (malformed, StatusCode::BAD_REQUEST),
            (unsupported, StatusCode::UNSUPPORTED_MEDIA_TYPE),
            (invalid, StatusCode::BAD_REQUEST),
            (mutation_over_get, StatusCode::METHOD_NOT_ALLOWED),
        ] {
            assert_eq!(
                (r.status, r.content_type()),
                (status, GQL),
                "{accept:?} {}",
                r.body
            );
        }
    }
}

/// H-3 (`PageRespectsAccept`): the `GraphiQL` page was served to any GET
/// without a query that listed `text/html` with q > 0, even when the
/// client preferred a GraphQL media type. §5.1: "the server MUST respect
/// the given Accept header and attempt to encode the response in the
/// highest priority media type listed that is supported by the server."
#[cfg(feature = "graphiql")]
#[tokio::test]
async fn h3_page_respects_accept_priorities() {
    let r = send(
        service(),
        get("", Some("application/json, text/html;q=0.5")),
    )
    .await;
    r.assert_error(StatusCode::BAD_REQUEST, "missing \"query\"");
    // Ties and higher priorities still get the page.
    for accept in [
        "text/html, application/json",
        "application/json;q=0.5, text/html",
    ] {
        let r = send(service(), get("", Some(accept))).await;
        assert!(r.content_type().starts_with("text/html"), "{accept}");
    }
}

/// H-4 (`PageOnlyWithoutQuery`): the page check looked for a literal
/// `query` key, while the parameters are decoded first, so a GET whose key
/// is percent-encoded (`%71uery`) got the page instead of its result.
#[cfg(feature = "graphiql")]
#[tokio::test]
async fn h4_encoded_query_key_is_a_graphql_request() {
    let r = send(
        service(),
        get("%71uery=%7Bhello%7D", Some("text/html, application/json")),
    )
    .await;
    assert_eq!(
        (r.status, r.content_type()),
        (StatusCode::OK, JSON),
        "{}",
        r.body
    );
    assert_eq!(r.body, r#"{"data":{"hello":"Hello, world!"}}"#);
}

fn head(query_string: &str) -> Request<Body> {
    Request::builder()
        .method(Method::HEAD)
        .uri(format!("/graphql?{query_string}"))
        .header("accept", "application/graphql-response+json")
        .body(Body::empty())
        .unwrap()
}

/// H-5 (`HeadIsServed`): HEAD was refused with `405`. RFC 9110 §9.1: "All
/// general-purpose servers MUST support the methods GET and HEAD", which the
/// draft defers to (§5 Note). HEAD is answered as GET would be, without a
/// body.
#[tokio::test]
async fn h5_head_is_answered_like_get() {
    let r = send(service(), head(&format!("query={}", enc("{ hello }")))).await;
    assert_eq!((r.status, r.content_type()), (StatusCode::OK, GQL));
    assert_eq!(r.body, "");
    assert_eq!(
        r.headers["content-length"],
        r#"{"data":{"hello":"Hello, world!"}}"#.len().to_string()
    );

    let r = send(
        service(),
        head(&format!("query={}", enc("mutation { incr(by: 1) }"))),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers["allow"], "POST");
    assert_eq!(r.body, "");

    // Other methods list HEAD as allowed.
    let r = send(
        service(),
        Request::builder()
            .method(Method::PUT)
            .uri("/graphql")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers["allow"], "GET, HEAD, POST");
}

mod extractor_response {
    use artemis_axum::{GraphQLRequest, GraphQLResponse, ResponseFormat};
    use artemis_core::{
        GraphQLError, Instrumentation, InstrumentationPhases, OPERATION_NOT_ALLOWED_CODE,
        RequestAction, RequestContext, Value,
    };
    use artemis_server::{
        OperationManifest, Response as GqlResponse, Server, TrustedOperationsConfig,
    };
    use axum::Router;
    use axum::body::Body;
    use axum::extract::State;
    use axum::routing::get;
    use http::header::ALLOW;
    use http::{Request, StatusCode};

    use super::common::{GQL, JSON, send};

    fn server_with_manifest() -> Server {
        let manifest = OperationManifest::new()
            .with_operation("bump-op", "mutation { bump }")
            .with_operation("hello-op", "{ hello }");
        Server::builder()
            .sdl("type Query { hello: String! } type Mutation { bump: Int! }")
            .query("hello", |_| Ok("hi"))
            .mutation("bump", |_| Ok(1_i64))
            .trusted_operations(TrustedOperationsConfig::allow_list(manifest))
            .build()
            .unwrap()
    }

    struct CustomResolver;
    impl Instrumentation for CustomResolver {
        fn phases(&self) -> InstrumentationPhases {
            InstrumentationPhases::REQUEST
        }
        fn supplies_documents(&self) -> bool {
            true
        }
        fn on_request_start(&self, ctx: &mut RequestContext<'_>) -> RequestAction {
            if ctx.document_id() == Some("bump-op") {
                ctx.set_query("mutation { bump }");
            }
            RequestAction::Continue
        }
    }

    fn server_with_custom_resolver() -> Server {
        Server::builder()
            .sdl("type Query { hello: String! } type Mutation { bump: Int! }")
            .query("hello", |_| Ok("hi"))
            .mutation("bump", |_| Ok(1_i64))
            .instrumentation(CustomResolver)
            .build()
            .unwrap()
    }

    /// R-1 (`spec/ExtractorResponse.tla`, `StatusMatchesResponse` / `DataIs2xx` /
    /// `RefusedBodyMatchesStatus`): mutating `pub GraphQLResponse.response` on an
    /// early GET persisted-mutation refusal left the private `refused` shadow
    /// field stale, emitting HTTP `405` + `Allow: POST` with a `{"data":...}`
    /// (or plain error) body.
    #[tokio::test]
    async fn r1_mutating_refused_response_updates_status_and_headers() {
        async fn replace_with_data(
            State(server): State<Server>,
            request: GraphQLRequest,
        ) -> GraphQLResponse {
            let mut resp = request.execute(&server).await;
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
            resp.response =
                GqlResponse::new(Some(Value::object([("ok", Value::from(true))])), Vec::new());
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.content_format(), ResponseFormat::Json);
            resp
        }

        async fn replace_with_plain_error(
            State(server): State<Server>,
            request: GraphQLRequest,
        ) -> GraphQLResponse {
            let mut resp = request.execute(&server).await;
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
            resp.response = GqlResponse::from_errors(vec![GraphQLError::new("custom error")]);
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            assert_eq!(resp.content_format(), ResponseFormat::GraphQLResponseJson);
            resp
        }

        let server = server_with_manifest();
        let data_app: Router = Router::new()
            .route("/graphql", get(replace_with_data))
            .with_state(server.clone());
        let r = send(
            data_app,
            Request::get("/graphql?documentId=bump-op")
                .header("accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "body: {}", r.body);
        assert_eq!(r.content_type(), JSON);
        assert!(r.headers.get(ALLOW).is_none(), "unexpected Allow header");
        assert_eq!(r.body, r#"{"data":{"ok":true}}"#);

        let err_app: Router = Router::new()
            .route("/graphql", get(replace_with_plain_error))
            .with_state(server);
        let r = send(
            err_app,
            Request::get("/graphql?documentId=bump-op")
                .header("accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "body: {}", r.body);
        assert_eq!(r.content_type(), GQL);
        assert!(r.headers.get(ALLOW).is_none(), "unexpected Allow header");
        assert_eq!(r.body, r#"{"errors":[{"message":"custom error"}]}"#);
    }

    /// R-2 (`spec/ExtractorResponse.tla`, `TwoTrackParity` /
    /// `RewrapPreservesStatus`): early refusal in `GraphQLRequest::execute` and
    /// late refusal from `server.execute` had different `response` shapes, so
    /// re-wrapping `GraphQLResponse::new(resp.response, resp.format)` silently
    /// downgraded an early `405` refusal to `400` without `Allow: POST`.
    #[tokio::test]
    async fn r2_rewrapping_early_and_late_refusals_preserves_405_and_matches() {
        async fn rewrap(State(server): State<Server>, request: GraphQLRequest) -> GraphQLResponse {
            let resp = request.execute(&server).await;
            assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(
                resp.response.errors[0]
                    .extensions
                    .get("code")
                    .and_then(Value::as_str),
                Some(OPERATION_NOT_ALLOWED_CODE)
            );
            let rebuilt = GraphQLResponse::new(resp.response, resp.format);
            assert_eq!(rebuilt.status(), StatusCode::METHOD_NOT_ALLOWED);
            rebuilt
        }

        let early_app: Router = Router::new()
            .route("/graphql", get(rewrap))
            .with_state(server_with_manifest());
        let late_app: Router = Router::new()
            .route("/graphql", get(rewrap))
            .with_state(server_with_custom_resolver());

        let early = send(
            early_app,
            Request::get("/graphql?documentId=bump-op")
                .header("accept", "application/graphql-response+json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let late = send(
            late_app,
            Request::get("/graphql?documentId=bump-op")
                .header("accept", "application/graphql-response+json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(early.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(early.headers.get(ALLOW).unwrap(), "POST");
        assert_eq!(early.content_type(), GQL);
        assert_eq!(
            early.body,
            r#"{"errors":[{"message":"mutations cannot be executed over GET; use POST"}]}"#
        );
        assert_eq!(
            (
                early.status,
                early.headers.get(ALLOW),
                early.content_type(),
                early.body.as_str()
            ),
            (
                late.status,
                late.headers.get(ALLOW),
                late.content_type(),
                late.body.as_str()
            )
        );
    }
}
