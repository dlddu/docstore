//! HTTP contract tests for the SQL databases under `/_db`.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use docstore::{api, sql::Databases, store::Store};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

struct Harness {
    dir: tempfile::TempDir,
    app: Router,
}

fn app(dir: &std::path::Path, timeout: Duration) -> Router {
    api::router_with_db(
        Arc::new(Store::open(dir).unwrap()),
        Arc::new(Databases::open(dir).unwrap().with_timeout(timeout)),
    )
}

impl Harness {
    fn new() -> Self {
        Self::with_timeout(Duration::from_secs(30))
    }

    fn with_timeout(timeout: Duration) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path(), timeout);
        Harness { dir, app }
    }

    fn restart(self) -> Self {
        let app = app(self.dir.path(), Duration::from_secs(30));
        Harness { dir: self.dir, app }
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&b).unwrap())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    async fn exec(&self, db: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, &format!("/_db/{db}/_exec"), Some(body))
            .await
    }

    async fn query(&self, db: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, &format!("/_db/{db}/_query"), Some(body))
            .await
    }
}

async fn notes(h: &Harness) {
    let (s, r) = h
        .exec(
            "notes",
            json!({"sql": "CREATE TABLE note (id INTEGER PRIMARY KEY, title TEXT NOT NULL UNIQUE, score REAL, meta TEXT);
                           CREATE INDEX note_score ON note(score);"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
}

#[tokio::test]
async fn exec_creates_database_and_query_reads_it_back() {
    let h = Harness::new();
    notes(&h).await;

    let (s, r) = h
        .exec(
            "notes",
            json!({"sql": "INSERT INTO note (title, score, meta) VALUES (?, ?, ?)",
                   "params": ["배포 메모", 1.5, {"tags": ["a"]}]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["rows_affected"], 1);
    assert_eq!(r["last_insert_rowid"], 1);

    let (s, r) = h
        .query(
            "notes",
            json!({"sql": "SELECT id, title, score, json_extract(meta, '$.tags[0]') AS tag, NULL AS empty FROM note WHERE title = ?1",
                   "params": ["배포 메모"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        r["columns"],
        json!(["id", "title", "score", "tag", "empty"])
    );
    assert_eq!(r["rows"], json!([[1, "배포 메모", 1.5, "a", null]]));
    assert_eq!(r["row_count"], 1);
    assert_eq!(r["truncated"], false);

    let (s, r) = h.call(Method::GET, "/_db", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r[0]["database"], "notes");
    assert!(r[0]["size_bytes"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn data_survives_restart_and_journal_is_delete() {
    let h = Harness::new();
    notes(&h).await;
    h.exec(
        "notes",
        json!({"sql": "INSERT INTO note (title) VALUES ('kept')"}),
    )
    .await;
    let h = h.restart();

    let (_, r) = h
        .query("notes", json!({"sql": "SELECT title FROM note"}))
        .await;
    assert_eq!(r["rows"], json!([["kept"]]));
    // WAL would be stored in the file and leave a -wal file next to it.
    let path = h.dir.path().join("sql/notes.sqlite");
    assert!(!h.dir.path().join("sql/notes.sqlite-wal").exists());
    let mode: String = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    assert!(h.dir.path().join("sql/notes.sqlite").exists());
}

#[tokio::test]
async fn query_missing_database_is_404_and_does_not_create_it() {
    let h = Harness::new();
    let (s, r) = h.query("nope", json!({"sql": "SELECT 1"})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(r["error"]["type"], "database_not_found_exception");
    let (_, r) = h.call(Method::GET, "/_db", None).await;
    assert_eq!(r, json!([]));
}

#[tokio::test]
async fn query_refuses_writes() {
    let h = Harness::new();
    notes(&h).await;
    let (s, r) = h.query("notes", json!({"sql": "DELETE FROM note"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(r["error"]["reason"].as_str().unwrap().contains("_exec"));
}

#[tokio::test]
async fn query_allows_one_statement_only() {
    let h = Harness::new();
    notes(&h).await;
    let (s, r) = h.query("notes", json!({"sql": "SELECT 1; SELECT 2"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(r["error"]["type"], "sql_exception");
}

#[tokio::test]
async fn exec_with_params_is_one_statement_without_params_a_batch() {
    let h = Harness::new();
    notes(&h).await;
    let (s, _) = h
        .exec(
            "notes",
            json!({"sql": "INSERT INTO note (title) VALUES (?); INSERT INTO note (title) VALUES ('b')",
                   "params": ["a"]}),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, r) = h
        .exec(
            "notes",
            json!({"sql": "BEGIN; INSERT INTO note (title) VALUES ('a'); INSERT INTO note (title) VALUES ('b'); COMMIT;"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["rows_affected"], 2);
}

#[tokio::test]
async fn transaction_never_outlives_its_request() {
    let h = Harness::new();
    notes(&h).await;
    let (s, r) = h
        .exec(
            "notes",
            json!({"sql": "BEGIN; INSERT INTO note (title) VALUES ('dangling');"}),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(r["error"]["reason"]
        .as_str()
        .unwrap()
        .contains("rolled back"));

    // A failing batch inside its own transaction is rolled back too.
    let (s, _) = h
        .exec(
            "notes",
            json!({"sql": "BEGIN; INSERT INTO note (title) VALUES ('x'); INSERT INTO note (title) VALUES ('x'); COMMIT;"}),
        )
        .await;
    assert_eq!(s, StatusCode::CONFLICT);

    let (_, r) = h
        .query("notes", json!({"sql": "SELECT count(*) FROM note"}))
        .await;
    assert_eq!(r["rows"], json!([[0]]));
}

#[tokio::test]
async fn constraint_violation_is_409() {
    let h = Harness::new();
    notes(&h).await;
    let insert = json!({"sql": "INSERT INTO note (title) VALUES (?)", "params": ["same"]});
    assert_eq!(h.exec("notes", insert.clone()).await.0, StatusCode::OK);
    let (s, r) = h.exec("notes", insert).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(r["error"]["type"], "constraint_violation_exception");
}

#[tokio::test]
async fn syntax_error_is_400_with_sqlite_message() {
    let h = Harness::new();
    let (s, r) = h.exec("x", json!({"sql": "CREAT TABLE t (a)"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(r["error"]["type"], "sql_exception");
    assert!(r["error"]["reason"].as_str().unwrap().contains("syntax"));
}

#[tokio::test]
async fn max_rows_truncates() {
    let h = Harness::new();
    let (s, _) = h
        .exec(
            "n",
            json!({"sql": "CREATE TABLE t AS WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 50) SELECT x FROM c"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, r) = h
        .query(
            "n",
            json!({"sql": "SELECT x FROM t ORDER BY x", "max_rows": 10}),
        )
        .await;
    assert_eq!(r["row_count"], 10);
    assert_eq!(r["truncated"], true);
    let (_, r) = h
        .query("n", json!({"sql": "SELECT x FROM t", "max_rows": 50}))
        .await;
    assert_eq!(r["truncated"], false);
    let (s, _) = h
        .query("n", json!({"sql": "SELECT 1", "max_rows": 0}))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn large_results_stop_at_byte_limit() {
    let h = Harness::new();
    let (s, _) = h
        .exec(
            "big",
            json!({"sql": "CREATE TABLE t AS WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 100) SELECT x, zeroblob(0) || printf('%.20000c', 'a') AS pad FROM c"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, r) = h.query("big", json!({"sql": "SELECT pad FROM t"})).await;
    assert_eq!(r["truncated"], true);
    let n = r["row_count"].as_u64().unwrap();
    assert!(
        (40..60).contains(&n),
        "{n} rows of ~20 KB under a 1 MiB cap"
    );
}

#[tokio::test]
async fn blobs_come_back_as_base64() {
    let h = Harness::new();
    h.exec(
        "b",
        json!({"sql": "CREATE TABLE t (b BLOB); INSERT INTO t VALUES (x'00ff10')"}),
    )
    .await;
    let (_, r) = h.query("b", json!({"sql": "SELECT b FROM t"})).await;
    assert_eq!(r["rows"], json!([[{"$base64": "AP8Q"}]]));
}

#[tokio::test]
async fn long_statement_is_interrupted() {
    let h = Harness::with_timeout(Duration::from_millis(200));
    h.exec("slow", json!({"sql": "CREATE TABLE t (a)"})).await;
    let (s, r) = h
        .query(
            "slow",
            json!({"sql": "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c) SELECT count(*) FROM c"}),
        )
        .await;
    assert_eq!(s, StatusCode::GATEWAY_TIMEOUT, "{r}");
    assert_eq!(r["error"]["type"], "timeout_exception");
    // The connection is usable afterwards.
    let (s, _) = h.query("slow", json!({"sql": "SELECT 1"})).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn attach_is_refused() {
    let h = Harness::new();
    let (s, _) = h
        .exec("a", json!({"sql": "ATTACH DATABASE 'other.sqlite' AS o"}))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(!h.dir.path().join("other.sqlite").exists());
}

#[tokio::test]
async fn invalid_names_and_bodies_are_400() {
    let h = Harness::new();
    for name in ["Upper", "_x", "a.b", "-a"] {
        let (s, r) = h.exec(name, json!({"sql": "SELECT 1"})).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(r["error"]["type"], "invalid_database_name_exception");
    }
    let (s, r) = h.exec("x", json!({"query": "SELECT 1"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(r["error"]["type"], "parsing_exception");
    let (s, _) = h.exec("x", json!({"sql": "SELECT 1", "max_rows": 5})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn documents_and_databases_share_the_server() {
    let h = Harness::new();
    let (s, _) = h
        .call(Method::PUT, "/idx/_doc/1", Some(json!({"title": "doc"})))
        .await;
    assert_eq!(s, StatusCode::CREATED);
    h.exec("idx", json!({"sql": "CREATE TABLE t (a)"})).await;
    let (s, r) = h
        .call(
            Method::POST,
            "/idx/_search",
            Some(json!({"query": {"match_all": {}}})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["hits"]["total"]["value"], 1);
    // `_db` is not an index.
    let (s, _) = h.call(Method::GET, "/_cat/indices", None).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn last_insert_rowid_belongs_to_the_request() {
    let h = Harness::new();
    notes(&h).await;
    let insert =
        |title: &str| json!({"sql": "INSERT INTO note (title) VALUES (?)", "params": [title]});

    let (_, r) = h.exec("notes", insert("a")).await;
    assert_eq!(r["last_insert_rowid"], 1);

    // A later request that inserts nothing reports 0, not the earlier rowid.
    let (s, r) = h
        .exec(
            "notes",
            json!({"sql": "DELETE FROM note WHERE title = 'none'"}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["last_insert_rowid"], 0, "{r}");

    // A rolled-back insert must not leak into the next request either.
    let (s, _) = h
        .exec(
            "notes",
            json!({"sql": "BEGIN; INSERT INTO note (title) VALUES ('gone');"}),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    for sql in [
        "DELETE FROM note WHERE title = 'gone'",
        "DROP INDEX note_score",
    ] {
        let (s, r) = h.exec("notes", json!({ "sql": sql })).await;
        assert_eq!(s, StatusCode::OK, "{sql}: {r}");
        assert_eq!(r["last_insert_rowid"], 0, "{sql}: {r}");
    }

    // An insert still reports its own rowid; the rolled-back one (2) was never kept.
    let (_, r) = h.exec("notes", insert("b")).await;
    assert_eq!(r["last_insert_rowid"], 2);
}

#[tokio::test]
async fn query_cannot_change_the_connection_others_use() {
    let h = Harness::new();
    let ddl = "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE c (p REFERENCES p (id));";
    h.exec("s", json!({"sql": ddl})).await;
    for sql in [
        "PRAGMA query_only = ON",
        "PRAGMA foreign_keys(0)",
        "pragma main.writable_schema = 1",
    ] {
        let (status, resp) = h.query("s", json!({"sql": sql})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{sql}: {resp}");
    }
    let (status, resp) = h
        .exec("s", json!({"sql": "INSERT INTO p VALUES (1)"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let (status, _) = h
        .exec("s", json!({"sql": "INSERT INTO c VALUES (99)"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    for sql in [
        "PRAGMA table_info(c)",
        "PRAGMA foreign_keys",
        "SELECT name FROM pragma_table_info('c')",
    ] {
        let (status, resp) = h.query("s", json!({"sql": sql})).await;
        assert_eq!(status, StatusCode::OK, "{sql}: {resp}");
        assert_eq!(resp["row_count"], 1, "{sql}: {resp}");
    }
}

#[tokio::test]
async fn exec_settings_end_with_the_request() {
    let h = Harness::new();
    let ddl = "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE c (p REFERENCES p (id));";
    h.exec("s", json!({"sql": ddl})).await;
    // Within one batch the setting holds, as a table rebuild needs.
    let (status, resp) = h
        .exec(
            "s",
            json!({"sql": "PRAGMA foreign_keys = OFF; INSERT INTO c VALUES (1);"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let (status, _) = h
        .exec("s", json!({"sql": "INSERT INTO c VALUES (2)"}))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    h.exec("s", json!({"sql": "PRAGMA query_only = ON"})).await;
    let (status, resp) = h
        .exec("s", json!({"sql": "INSERT INTO p VALUES (1)"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
}
