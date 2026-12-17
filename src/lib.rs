//! docstore: a tiny document store that speaks the slice of the OpenSearch
//! REST API used by homelab-k3s-mcp, persisting each document as a JSON file,
//! plus named SQLite databases (`/_db`) on the same data volume.

pub mod analysis;
pub mod api;
pub mod auth;
pub mod error;
pub mod search;
pub mod sql;
pub mod store;
pub mod tenant;
