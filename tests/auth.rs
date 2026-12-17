//! HTTP contract tests for basic auth (`AUTH_USERNAME` / `AUTH_PASSWORD`).

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use docstore::{api, auth, auth::BasicAuth, tenant::Tenants};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

fn app(dir: &Path, previous: Option<&str>) -> Router {
    let app = api::router_with_tenants(Arc::new(Tenants::open(dir).unwrap()));
    auth::protect(app, BasicAuth::new("mcp", "s3:cret", previous).unwrap())
}

fn basic(credentials: &str) -> String {
    format!("Basic {}", BASE64_STANDARD.encode(credentials))
}

async fn status(app: &Router, method: Method, path: &str, header: Option<&str>) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(h) = header {
        req = req.header("authorization", h);
    }
    let req = req.body(Body::from(r#"{"title":"x"}"#)).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn every_path_but_healthz_needs_the_credential() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), None);
    let ok = basic("mcp:s3:cret");

    for (method, path, authorized) in [
        (Method::GET, "/", 200),
        (Method::PUT, "/notes/_doc/1", 201),
        (Method::GET, "/notes/_doc/1", 200),
        (Method::GET, "/_count", 200),
        (Method::GET, "/_cat/indices", 200),
        (Method::GET, "/_db", 200),
        (Method::GET, "/_tenant", 200),
        (Method::PUT, "/_tenant/_system/notes/_doc/1", 201),
        (Method::GET, "/_tenant/_system/_db", 200),
        (Method::GET, "/_tenant/a/healthz", 200),
        (Method::DELETE, "/notes/_doc/1", 200),
        // Paths that do not exist are refused before they are looked up.
        (Method::GET, "/no/such/endpoint", 404),
        (Method::GET, "/healthz/", 404),
        (Method::GET, "//healthz", 404),
    ] {
        assert_eq!(
            status(&app, method.clone(), path, None).await,
            StatusCode::UNAUTHORIZED,
            "{method} {path} without a credential"
        );
        assert_eq!(
            status(&app, method.clone(), path, Some(&ok)).await.as_u16(),
            authorized,
            "{method} {path} with the credential"
        );
    }
    assert_eq!(
        status(&app, Method::GET, "/healthz", None).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn a_refused_write_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), None);
    let path = "/_tenant/new/notes/_doc/1";
    assert_eq!(
        status(&app, Method::PUT, path, Some(&basic("mcp:wrong"))).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&app, Method::GET, path, Some(&basic("mcp:s3:cret"))).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn wrong_or_malformed_credentials_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), None);
    for header in [
        basic("mcp:"),
        basic("mcp:s3"),
        basic("mcp:s3:cret "),
        basic("MCP:s3:cret"),
        basic(":s3:cret"),
        basic("mcp"),
        basic(""),
        "Basic".into(),
        "Basic ".into(),
        "Basic not-base64!".into(),
        "Bearer s3:cret".into(),
        BASE64_STANDARD.encode("mcp:s3:cret"),
    ] {
        assert_eq!(
            status(&app, Method::GET, "/_count", Some(&header)).await,
            StatusCode::UNAUTHORIZED,
            "{header}"
        );
    }
    // The scheme is case-insensitive (RFC 9110).
    let lower = basic("mcp:s3:cret").replace("Basic", "basic");
    assert_eq!(
        status(&app, Method::GET, "/_count", Some(&lower)).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_previous_password_works_until_it_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let old = basic("mcp:old");
    for (previous, expected) in [
        (Some("old"), StatusCode::OK),
        (None, StatusCode::UNAUTHORIZED),
        (Some(""), StatusCode::UNAUTHORIZED),
    ] {
        let app = app(dir.path(), previous);
        assert_eq!(
            status(&app, Method::GET, "/_count", Some(&old)).await,
            expected
        );
        assert_eq!(
            status(&app, Method::GET, "/_count", Some(&basic("mcp:s3:cret"))).await,
            StatusCode::OK
        );
        // An empty "previous" must not become an accepted empty password.
        assert_eq!(
            status(&app, Method::GET, "/_count", Some(&basic("mcp:"))).await,
            StatusCode::UNAUTHORIZED
        );
    }
}

#[tokio::test]
async fn refusals_are_opensearch_shaped_and_ask_for_basic() {
    let dir = tempfile::tempdir().unwrap();
    let req = Request::get("/_count").body(Body::empty()).unwrap();
    let resp = app(dir.path(), None).oneshot(req).await.unwrap();
    let challenge = resp.headers()["www-authenticate"].to_str().unwrap();
    assert!(challenge.starts_with("Basic realm="), "{challenge}");
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], 401);
    assert_eq!(body["error"]["type"], "security_exception");
}

#[test]
fn only_a_complete_configuration_or_none_is_accepted() {
    let from = |vars: &[(&str, &str)]| {
        BasicAuth::from_vars(|name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| (*v).into())
        })
        .map(|auth| auth.is_some())
    };
    let (u, p, prev) = ("AUTH_USERNAME", "AUTH_PASSWORD", "AUTH_PASSWORD_PREVIOUS");

    assert_eq!(from(&[]), Ok(false));
    assert_eq!(from(&[(u, "mcp"), (p, "x")]), Ok(true));
    assert_eq!(from(&[(u, "mcp"), (p, "x"), (prev, "y")]), Ok(true));
    assert_eq!(from(&[(u, "mcp"), (p, "x"), (prev, "")]), Ok(true));

    for broken in [
        &[(u, "mcp")][..],
        &[(p, "x")],
        &[(prev, "y")],
        &[(u, ""), (p, "")],
        &[(u, "mcp"), (p, "")],
        &[(u, ""), (p, "x")],
        &[(u, "a:b"), (p, "x")],
    ] {
        assert!(from(broken).is_err(), "{broken:?}");
    }
}
