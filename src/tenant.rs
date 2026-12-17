//! Tenants: separate document stores and SQL databases behind one server.
//!
//! Everything the API serves exists once per tenant. `/_tenant/{name}/<path>`
//! serves `<path>` from that tenant, and a path without the prefix is the
//! `default` tenant's, which is where every document written before tenants
//! existed already lives: its files stay directly under the data directory,
//! the others' under `<root>/tenants/<name>/`.
//!
//! The tenant is in the path rather than in a header so that a server without
//! tenants (an older docstore, OpenSearch) refuses the request instead of
//! ignoring the header and mixing everybody's data.
//!
//! Tenants are separation, not access control: whoever may call docstore at all
//! ([`crate::auth`]) can name any tenant. Which one a user gets is decided by the
//! caller (homelab-k3s-mcp).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use axum::Router;

use crate::api;
use crate::error::ApiError;
use crate::sql::Databases;
use crate::store::Store;

/// The tenant of requests that name none.
pub const DEFAULT: &str = "default";
const DIR: &str = "tenants";
const MAX_NAME: usize = 64;

pub struct Tenant {
    pub store: Arc<Store>,
    pub dbs: Arc<Databases>,
    /// The whole API, bound to this tenant's data.
    pub(crate) router: Router,
}

impl Tenant {
    fn open(root: PathBuf) -> std::io::Result<Arc<Tenant>> {
        let store = Arc::new(Store::open(&root)?);
        let dbs = Arc::new(Databases::open(&root)?);
        let router = api::tenant_router(store.clone(), dbs.clone());
        Ok(Arc::new(Tenant { store, dbs, router }))
    }

    /// How many indices and documents it holds, and its databases by name.
    pub fn usage(&self) -> Result<Usage, ApiError> {
        let (indices, docs) = self.store.with_indices(None, |s| {
            (s.len(), s.iter().map(|(_, d)| d.len()).sum::<usize>())
        })?;
        Ok(Usage {
            indices,
            docs,
            databases: self.dbs.list()?.into_iter().map(|(n, _)| n).collect(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub indices: usize,
    pub docs: usize,
    pub databases: Vec<String>,
}

impl Usage {
    fn is_empty(&self) -> bool {
        self.indices == 0 && self.databases.is_empty()
    }
}

pub struct Tenants {
    root: PathBuf,
    open: RwLock<BTreeMap<String, Arc<Tenant>>>,
}

impl Tenants {
    /// Opens the default tenant and every tenant found on disk.
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Tenants> {
        let root = root.into();
        let mut open = BTreeMap::new();
        open.insert(DEFAULT.to_string(), Tenant::open(root.clone())?);
        let dir = root.join(DIR);
        if dir.exists() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if name == DEFAULT || validate_name(name).is_err() || !entry.file_type()?.is_dir() {
                    continue;
                }
                open.insert(name.to_string(), Tenant::open(entry.path())?);
            }
        }
        Ok(Tenants {
            root,
            open: RwLock::new(open),
        })
    }

    /// The tenant called `name`. One that holds nothing yet behaves as an
    /// empty server and leaves no trace on disk until its first write.
    pub fn get(&self, name: &str) -> Result<Arc<Tenant>, ApiError> {
        validate_name(name)?;
        if let Some(t) = self
            .open
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
        {
            return Ok(t.clone());
        }
        // Opened under the write lock: two stores over one directory would not
        // see each other's documents.
        let mut open = self.open.write().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = open.get(name) {
            return Ok(t.clone());
        }
        let tenant = Tenant::open(self.root.join(DIR).join(name)).map_err(ApiError::io)?;
        open.insert(name.to_string(), tenant.clone());
        Ok(tenant)
    }

    /// The default tenant and every other one that holds something, by name.
    pub fn list(&self) -> Result<Vec<(String, Usage)>, ApiError> {
        let open: Vec<(String, Arc<Tenant>)> = self
            .open
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(n, t)| (n.clone(), t.clone()))
            .collect();
        let mut out = Vec::new();
        for (name, tenant) in open {
            let usage = tenant.usage()?;
            if name == DEFAULT || !usage.is_empty() {
                out.push((name, usage));
            }
        }
        Ok(out)
    }
}

/// `[a-z0-9_-]`, up to 64 characters, not starting with `-`. A leading `_` is
/// allowed so a caller can keep its own bookkeeping in a tenant whose name it
/// never hands out.
pub fn validate_name(name: &str) -> Result<(), ApiError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && !name.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "invalid_tenant_name_exception",
            format!("Invalid tenant name [{name}], must be 1-{MAX_NAME} of [a-z0-9_-] not starting with '-'"),
        ))
    }
}
