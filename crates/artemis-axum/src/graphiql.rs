//! The `GraphiQL` IDE page (feature `graphiql`).
//!
//! The page loads `GraphiQL` and React from unpkg at pinned versions, so the
//! browser needs network access to the CDN. [`crate::GraphQL`] serves it to
//! browsers on its own path; mount [`page`] yourself to serve it elsewhere:
//!
//! ```
//! use artemis_axum::graphiql;
//! use axum::Router;
//! use axum::routing::get;
//!
//! let app: Router = Router::new().route("/ide", get(|| async { graphiql::page(Some("/graphql")) }));
//! ```

use artemis_core::Value;
use axum::response::Html;

/// Pinned `GraphiQL` version loaded by the page.
pub const GRAPHIQL_VERSION: &str = "3.8.3";
/// Pinned React version loaded by the page.
pub const REACT_VERSION: &str = "18.3.1";

/// The `GraphiQL` page querying `endpoint` (a URL or path), or — for `None`
/// — the URL the page itself was served from.
pub fn page(endpoint: Option<&str>) -> Html<String> {
    Html(html(endpoint))
}

/// The `GraphiQL` page's HTML (see [`page`]).
pub fn html(endpoint: Option<&str>) -> String {
    // A JSON string literal is a valid JS literal; escape `<` so the
    // endpoint can never close the script element.
    let endpoint = endpoint.map_or_else(
        || "null".to_owned(),
        |e| {
            Value::String(e.to_owned())
                .to_json_string()
                .replace('<', "\\u003c")
        },
    );
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>GraphiQL</title>
<style>body {{ margin: 0; }} #graphiql {{ height: 100vh; }}</style>
<link rel="stylesheet" href="https://unpkg.com/graphiql@{GRAPHIQL_VERSION}/graphiql.min.css">
</head>
<body>
<div id="graphiql">Loading GraphiQL…</div>
<script crossorigin src="https://unpkg.com/react@{REACT_VERSION}/umd/react.production.min.js"></script>
<script crossorigin src="https://unpkg.com/react-dom@{REACT_VERSION}/umd/react-dom.production.min.js"></script>
<script crossorigin src="https://unpkg.com/graphiql@{GRAPHIQL_VERSION}/graphiql.min.js"></script>
<script>
  const endpoint = {endpoint};
  const url = new URL(endpoint ?? window.location.pathname, window.location.href).href;
  const fetcher = GraphiQL.createFetcher({{ url }});
  ReactDOM.createRoot(document.getElementById("graphiql"))
    .render(React.createElement(GraphiQL, {{ fetcher }}));
</script>
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_is_escaped() {
        let html = html(Some("/x</script><script>alert(1)//"));
        assert!(!html.contains("</script><script>alert"), "{html}");
        assert!(
            html.contains(r#"const endpoint = "/x\u003c/script>"#),
            "{html}"
        );
        assert!(super::html(None).contains("const endpoint = null;"));
    }
}
