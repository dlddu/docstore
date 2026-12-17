# docstore

A tiny document store that speaks the slice of the OpenSearch REST API used by
the [homelab-k3s-mcp](https://github.com/dlddu/homelab-k3s-mcp) `opensearch_*`
tools, and keeps every document as a JSON file on disk (an EFS volume in the
homelab). It replaces an OpenSearch Serverless collection whose minimum cost was
out of proportion to a few hundred notes.

It is **not** a general OpenSearch replacement: no mappings, aggregations,
bulk API, or query DSL beyond `simple_query_string` / `match_all`.

Next to the documents it also keeps named **SQL databases** (SQLite files on
the same volume) for data that wants tables rather than search; see
[SQL databases](#sql-databases).

## API

| Method | Path | Behaviour |
| --- | --- | --- |
| `POST`/`GET` | `/_search`, `/{index}/_search` | Body `{"size", "from", "query": {"simple_query_string": {"query"}}}`. `size` defaults to 10, `from + size` ≤ 10 000. `{index}` may be a comma list with `*` wildcards; a missing concrete index is `404 index_not_found_exception`. |
| `POST` | `/{index}/_doc` | Create with a generated 20-char id → `201 {"result":"created"}` |
| `PUT`/`POST` | `/{index}/_doc/{id}` | Upsert → `201 created` or `200 updated`. The index is created on first write. |
| `GET` | `/{index}/_doc/{id}` | `{"found": true, "_source"}` or `404 {"found": false}` |
| `DELETE` | `/{index}/_doc/{id}` | `200 {"result":"deleted"}` or `404 {"result":"not_found"}` (also for a missing index) |
| `GET` | `/_count`, `/{index}/_count` | `{"count": n}` |
| `GET` | `/_cat/indices` | `[{"index", "docs.count"}]` |
| `POST`/`GET` | `/_refresh`, `/{index}/_refresh` | No-op (writes are already visible); accepted so OpenSearch clients run unchanged |
| `GET` | `/_db` | `[{"database", "size_bytes"}]` |
| `POST` | `/_db/{name}/_query` | One read-only statement → rows (see [SQL databases](#sql-databases)) |
| `POST` | `/_db/{name}/_exec` | One statement with `params`, or a batch without → `{"rows_affected", "last_insert_rowid"}` |
| any | `/_tenant/{tenant}/<path>` | Any path above, in that tenant's own data (see [Tenants](#tenants)) |
| `GET` | `/_tenant` | `[{"tenant", "indices", "docs", "databases": [name, ...]}]` |
| `GET` | `/healthz`, `/` | Liveness / version (`/healthz` never needs a credential) |

Errors use the OpenSearch shape `{"error": {"type", "reason"}, "status"}`.
Index names follow OpenSearch rules (lowercase, no `\/*?"<>| ,#:`, no leading
`_ - +`). Documents must be JSON objects; key order is preserved.

### Search

`simple_query_string` subset: words are OR-ed, `+word` must match, `-word`
must not, `"a phrase"` must appear adjacently within one value, `word*` is a
prefix query and a lone `*` matches everything (score 1). `|`, `(`, `)` and
`~N` are accepted and ignored.

Documents are indexed the way OpenSearch's default dynamic mapping would:
every string is a `text` field (analyzed like the `standard` analyzer:
alphanumeric runs in any script, lower-cased) and, up to 256 characters, also
a `<path>.keyword` field holding the exact value; numbers and booleans are
exact-value fields; date-looking strings (`2026-10-30`,
`2026-10-30T14:00:00+09:00`, `2026/10/30`) are skipped, as date detection
would map them to `date` fields. Ranking is per-field BM25 summed over fields
(`most_fields`, Lucene's formula, k1 1.2, b 0.75), so a hit in a short, rare
field such as a title or a tag outweighs the same word deep in a long body.
Exact-value fields match a query word equal to a whole value (case-sensitive)
and carry no length normalization. Non-ASCII words additionally match longer
words they prefix at half weight, so `배포` finds `배포를`.

Writes are visible to the next search immediately (no refresh interval).

### Compatibility with OpenSearch

`tests/compat/compat.py` sends the same requests to a real OpenSearch 2.x
(security plugin off) and to docstore, and CI fails if statuses, write
results, matched document sets, totals or `_source` round trips differ, or if
the top hit differs on corpora built so that per-field scoring decides it. So a
client of this API can be pointed back at OpenSearch, and data moves either
way with `match_all` + `from/size` reads and `_doc` PUTs.

Known differences (not compared):

- **Exact scores.** Ranking uses the same per-field BM25, but scores are not
  bit-identical (Lucene quantizes field lengths; numeric and boolean matches
  score a constant there).
- **`-word` alone.** With the default `OR` operator, OpenSearch treats
  `a -b` as "a, or anything without b"; docstore requires a positive match.
- **Non-ASCII prefixes.** docstore also matches longer non-ASCII words a
  query word prefixes (`배포` → `배포를`); OpenSearch's standard analyzer
  does not.
- **Mapping is per value, not per index.** OpenSearch fixes a field's type
  from the first document that has it; docstore decides per value (a date
  string in a field that is otherwise text is still skipped).
- **Refresh.** OpenSearch needs a refresh (about 1 s) before a write is
  searchable; docstore does not.
- **Errors.** A delete in a missing index is `404` on both, but OpenSearch
  answers with an `index_not_found_exception` body rather than
  `{"result": "not_found"}`.

## SQL databases

A database is one SQLite file named in the path (`[a-z0-9_-]`, up to 64
characters, starting with a letter or digit). `_exec` creates it on first use;
`_query` on a database that does not exist is `404 database_not_found_exception`.
`/_db` cannot collide with an index, as index names never start with `_`.

Body for both: `{"sql": "...", "params": [...]}`, plus `"max_rows"` for
`_query`. Parameters bind positionally to `?`/`?N`: strings as text, integers
and floats as numbers, booleans as 0/1, `null` as NULL, arrays and objects as
their JSON text (so `json_extract` works on them).

```
POST /_db/notes/_query  {"sql": "SELECT id, title FROM note WHERE score > ?", "params": [1]}
→ {"took": 0, "columns": ["id", "title"], "rows": [[1, "a"]], "row_count": 1, "truncated": false}
```

- **`_query`** runs exactly one statement, and only one that does not write
  (`sqlite3_stmt_readonly`). Up to `max_rows` rows (default 1 000, at most
  10 000) and about 1 MiB of rows come back; `truncated` says whether more
  were left. Integers and reals are JSON numbers, text is a string, blobs are
  `{"$base64": "..."}`.
  `PRAGMA`s that set something are refused, as they would change the
  connection later requests use.
- **`_exec`** with `params` runs one statement; without `params` it runs the
  whole text as a batch (`CREATE TABLE ...; CREATE INDEX ...;`).
  `rows_affected` counts every row changed by the request, and
  `last_insert_rowid` is the rowid of the last `INSERT` the request ran — 0
  when it ran none, never a value left over from an earlier request (SQLite
  keeps it per connection, through rollbacks, so it is cleared before each
  `_exec`). An `INSERT` this request rolled back itself (`BEGIN; INSERT ...;
  ROLLBACK;`) still shows here.
- **One request, one unit of work.** A transaction still open when a request
  ends is rolled back and the request fails, so `BEGIN ... COMMIT` goes in one
  `_exec` batch. A failing batch rolls back its own transaction. A `PRAGMA`
  setting holds until the end of its `_exec` and is then undone.
- A statement is interrupted after 30 s (`504 timeout_exception`). Constraint
  violations are `409 constraint_violation_exception`, a locked database
  `503 database_busy_exception`, other SQL errors `400 sql_exception` with
  SQLite's message.
- `ATTACH` is disabled; a database reaches only its own file.

Each database has one connection, used by one request at a time, set up for
the NFS (EFS) volume: `journal_mode=DELETE` (WAL needs shared memory between
processes, which NFS does not provide; the mode is set and read back on every
open), `synchronous=FULL` (the only durable level with a rollback journal),
`busy_timeout=5000`, `foreign_keys=ON`, and `temp_store=MEMORY` since the root
file system is read-only.

## Tenants

Indices and SQL databases exist once per tenant. `/_tenant/{tenant}/<path>`
serves `<path>` from that tenant: searches, counts and listings see only its
data, and the same index, id or database name in two tenants is two things. A
path without the prefix is the `default` tenant's.

```
PUT  /_tenant/team-a/notes/_doc/1        {"title": "..."}
POST /_tenant/team-a/_db/ledger/_query   {"sql": "SELECT ..."}
```

Names are 1-64 of `[a-z0-9_-]`, not starting with `-`; anything else is
`400 invalid_tenant_name_exception`. A tenant needs no setup: it appears on its
first write, and until then reads as an empty server.

This is separation, not access control: any client that may call docstore at all
(see [Authentication](#authentication)) can name any tenant. homelab-k3s-mcp decides the tenant
of each `opensearch_*` / `db_*` call from who is calling. The tenant is in the
path, not a header, so that a server without tenants (an older docstore,
OpenSearch) answers with an error instead of ignoring it and mixing the data.

## Storage

```
$DATA_DIR/indices/<index>/<percent-encoded id>.json   # {"_index","_id","_source"}
$DATA_DIR/sql/<database>.sqlite                       # SQL databases
$DATA_DIR/tenants/<tenant>/{indices,sql}/...          # the same, per tenant
```

The first two are the `default` tenant, so data written before tenants existed
stays where it is.

Each write goes to a temp file, is fsync-ed and renamed into place, so a crash
never leaves a torn document. All documents are loaded into memory at start-up
(milliseconds for thousands of documents). Run **one** replica: the process
owns its directory and does not coordinate with other writers.

Backups are plain files: `tar` the data directory. For a consistent copy of a
database while the server runs, copy it with SQLite's backup API or
`VACUUM INTO` (for example from a one-off pod mounting the volume read-only),
or stop the server first.

To move documents between docstore and OpenSearch in either direction (each
side optionally basic or SigV4 `es`/`aoss` authenticated), use
`scripts/copy_documents.py`; it copies every document with its index and id
and reads each one back to verify. A docstore URL ending in `/_tenant/<tenant>`
copies that tenant only. It is stdlib-only, so it runs as a bare
`python:3.12-slim` Job.

## Configuration

| Env | Default | |
| --- | --- | --- |
| `DATA_DIR` | `/data` | Store root |
| `LISTEN_ADDR` | `0.0.0.0:9200` | HTTP listen address |
| `RUST_LOG` | `info` | Log filter (JSON logs to stdout) |
| `AUTH_USERNAME`, `AUTH_PASSWORD` | unset | Credential every request must carry |
| `AUTH_PASSWORD_PREVIOUS` | unset | A second accepted password, while replacing the first |

### Authentication

With `AUTH_USERNAME` and `AUTH_PASSWORD` set, every request except `/healthz`
needs them as HTTP basic auth; anything else is `401 security_exception`, and
refusals are logged. With neither set, docstore serves anyone who can connect
and logs a warning at start-up. Setting only one of them, or an empty value, is
an error at start-up, so a broken Secret never turns authentication off.

Production has it on (`deploy/overlays/prod`), from the Secret `docstore-auth` that
flux-cd-apps syncs from SSM `/flux-cd/docstore/auth`; the pod does not start
without that Secret.

It is one shared credential for one client, homelab-k3s-mcp, sent in the clear
like the rest of the traffic: keep docstore inside the cluster either way.

To replace the password: set the new one as `AUTH_PASSWORD` and the old one as
`AUTH_PASSWORD_PREVIOUS`, restart docstore, switch the client, then remove
`AUTH_PASSWORD_PREVIOUS`.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
./scripts/smoke.sh <image>   # container test with a volume and a restart
AUTH=user:password ./scripts/smoke.sh <image>   # the same, with authentication on
python3 tests/compat/compat.py <opensearch-url> <docstore-url>
```

## CI and deployment

Pull requests have one required check, `pr-gate` (`.github/workflows/pr.yml`).
It first publishes `ghcr.io/dlddu/docstore:<head sha>` (arm64, `image.yml`), then
runs `test.yml` against that exact image:

- `fmt + clippy + test`
- `OpenSearch compatibility` — `tests/compat/compat.py` against a real OpenSearch
- `e2e (kind)` — deploys `deploy/overlays/e2e` with the published image and runs
  `scripts/smoke.sh` over HTTP with authentication on, including a pod restart on
  a persistent volume

Tests do not run again on `main`. A push to `main` that touches the image
(`Dockerfile`, `Cargo.*`, `src/`) or the production manifests (`deploy/base`,
`deploy/overlays/prod`) publishes `ghcr.io/dlddu/docstore:<sha>` and
force-pushes the `deploy` branch: that commit
plus one commit pinning the image in `deploy/` to `<sha>` (trailer
`Source-Commit: <sha>`). Production follows `deploy`: Flux in
[dlddu/flux-cd-apps](https://github.com/dlddu/flux-cd-apps) applies
`deploy/overlays/prod` from it (`cluster/docstore.yaml`, which also adds the
Sablier scale-to-zero labels). The IngressRoute, Sablier middleware and VPA live
in that repo under `apps/docstore`.

- Image tags are commit SHAs only; there is no `latest`. The `image:` line on
  `main` is a placeholder and does not affect production.
- Roll back by merging a revert PR into `main`; that publishes and pins a new SHA.
- Merges that only change docs, tests, scripts, the e2e overlay or other
  workflows are skipped (`paths` in `image.yml`), so they do not restart the
  pod and `deploy` may lag `main`. To see what production runs, read the
  `Source-Commit` trailer of the tip of `deploy`.
