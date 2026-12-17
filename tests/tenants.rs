//! HTTP contract tests for tenants (`/_tenant/{name}/...`).

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use docstore::{api, tenant::Tenants};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

fn app(dir: &Path) -> Router {
    api::router_with_tenants(Arc::new(Tenants::open(dir).unwrap()))
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let body = body.map_or(Body::empty(), |b| {
        Body::from(serde_json::to_vec(&b).unwrap())
    });
    let req = Request::builder()
        .method(method)
        .uri(path)
        .body(body)
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
    )
}

async fn put(app: &Router, path: &str, doc: Value) -> StatusCode {
    call(app, Method::PUT, path, Some(doc)).await.0
}

async fn total(app: &Router, path: &str, query: &str) -> Value {
    let body = json!({"query": {"simple_query_string": {"query": query}}});
    let (status, resp) = call(app, Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    resp["hits"]["total"]["value"].clone()
}

async fn sql(app: &Router, path: &str, sql: &str) -> (StatusCode, Value) {
    call(app, Method::POST, path, Some(json!({"sql": sql}))).await
}

#[tokio::test]
async fn documents_do_not_cross_tenants() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let created = StatusCode::CREATED;
    assert_eq!(
        put(&app, "/docs/_doc/1", json!({"t": "apple default"})).await,
        created
    );
    assert_eq!(
        put(&app, "/_tenant/a/docs/_doc/1", json!({"t": "apple a"})).await,
        created
    );
    assert_eq!(
        put(&app, "/_tenant/b/other/_doc/1", json!({"t": "apple b"})).await,
        created
    );

    // Same index, same id, three separate documents; "every index" means the
    // tenant's own.
    assert_eq!(total(&app, "/_search", "apple").await, 1);
    assert_eq!(total(&app, "/_tenant/a/_search", "apple").await, 1);
    assert_eq!(total(&app, "/_tenant/a/*/_search", "default").await, 0);
    assert_eq!(total(&app, "/_tenant/b/_all/_search", "a").await, 0);
    let (status, _) = call(&app, Method::POST, "/_tenant/b/docs/_search", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(&app, Method::DELETE, "/_tenant/b/docs/_doc/1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, Method::DELETE, "/_tenant/a/docs/_doc/1", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, doc) = call(&app, Method::GET, "/docs/_doc/1", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc["_source"]["t"], "apple default");
}

#[tokio::test]
async fn databases_do_not_cross_tenants() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let ok = StatusCode::OK;
    let make = "CREATE TABLE t (v); INSERT INTO t VALUES ('a-only')";
    assert_eq!(sql(&app, "/_tenant/a/_db/notes/_exec", make).await.0, ok);
    for other in [
        "/_db/notes/_query",
        "/_tenant/b/_db/notes/_query",
        "/_tenant/default/_db/notes/_query",
    ] {
        let (status, resp) = sql(&app, other, "SELECT v FROM t").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{other}: {resp}");
    }
    let (_, list) = call(&app, Method::GET, "/_db", None).await;
    assert_eq!(list, json!([]));

    // SQL itself is no way round: neither reading nor writing another file.
    let target = dir.path().join("tenants/a/sql/notes.sqlite");
    let stray = dir.path().join("tenants/a/sql/stray.sqlite");
    for stmt in [
        format!("ATTACH '{}' AS x", target.display()),
        format!("VACUUM INTO '{}'", stray.display()),
    ] {
        let (status, resp) = sql(&app, "/_tenant/b/_db/mine/_exec", &stmt).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{stmt}: {resp}");
    }
    assert!(!stray.exists());
}

#[tokio::test]
async fn default_tenant_is_the_unprefixed_api_and_its_old_files() {
    let dir = tempfile::tempdir().unwrap();
    // A data directory written before tenants existed.
    let index = dir.path().join("indices/claude-docs");
    std::fs::create_dir_all(&index).unwrap();
    std::fs::write(
        index.join("old.json"),
        r#"{"_index":"claude-docs","_id":"old","_source":{"title":"before tenants"}}"#,
    )
    .unwrap();

    let app = app(dir.path());
    assert_eq!(total(&app, "/_search", "before").await, 1);
    assert_eq!(total(&app, "/_tenant/default/_search", "before").await, 1);
    put(
        &app,
        "/_tenant/default/claude-docs/_doc/new",
        json!({"title": "x"}),
    )
    .await;
    assert!(index.join("new.json").exists());
    assert!(!dir.path().join("tenants").exists());
}

#[tokio::test]
async fn tenants_survive_a_restart_and_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let first = app(dir.path());
    // An id that needs percent-encoding goes through the prefix unchanged.
    put(&first, "/_tenant/a/docs/_doc/x%2Fy", json!({"t": "kept"})).await;
    sql(&first, "/_tenant/_system/_db/m/_exec", "CREATE TABLE t (v)").await;
    drop(first);

    let app = app(dir.path());
    let (status, doc) = call(&app, Method::GET, "/_tenant/a/docs/_doc/x%2Fy", None).await;
    assert_eq!(
        (status, &doc["_id"]),
        (StatusCode::OK, &json!("x/y")),
        "{doc}"
    );
    let (_, list) = call(&app, Method::GET, "/_tenant", None).await;
    assert_eq!(
        list,
        json!([
            {"tenant": "_system", "indices": 0, "docs": 0, "databases": ["m"]},
            {"tenant": "a", "indices": 1, "docs": 1, "databases": []},
            {"tenant": "default", "indices": 0, "docs": 0, "databases": []},
        ])
    );
}

#[tokio::test]
async fn reading_an_unused_tenant_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    assert_eq!(total(&app, "/_tenant/typo/_search", "*").await, 0);
    sql(&app, "/_tenant/typo/_db/x/_query", "SELECT 1").await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn bad_names_and_nested_prefixes_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let long = "x".repeat(65);
    for name in ["Upper", "..", "%2E%2E", "a%2Fb", "-a", "a.b", "", &long] {
        let path = format!("/_tenant/{name}/docs/_doc/1");
        let (status, resp) = call(&app, Method::PUT, &path, Some(json!({}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {resp}");
        assert_eq!(resp["error"]["type"], "invalid_tenant_name_exception");
    }
    // The prefix is read once: a tenant cannot name another one from inside.
    let nested = "/_tenant/a/_tenant/b/docs/_doc/1";
    let (status, _) = call(&app, Method::PUT, nested, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, Method::GET, "/_tenant/a/_tenant", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn concurrent_first_writes_share_one_store() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let writes = (0..16).map(|i| {
        let app = app.clone();
        tokio::spawn(async move {
            put(
                &app,
                &format!("/_tenant/new/docs/_doc/{i}"),
                json!({"t": "w"}),
            )
            .await
        })
    });
    for w in writes.collect::<Vec<_>>() {
        assert_eq!(w.await.unwrap(), StatusCode::CREATED);
    }
    assert_eq!(total(&app, "/_tenant/new/_search", "w").await, 16);
}
