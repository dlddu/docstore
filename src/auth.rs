//! Optional HTTP basic auth in front of the whole API.
//!
//! One shared credential, for the one client docstore has (homelab-k3s-mcp).
//! It answers "may this caller talk to docstore at all", not "which tenant may
//! it use": a caller with the credential can still name any tenant, and
//! choosing the right one stays that client's job (see [`crate::tenant`]).
//!
//! `/healthz` is open so that Kubernetes probes work without the credential.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use base64::prelude::{Engine, BASE64_STANDARD};
use sha2::{Digest, Sha256};

use crate::error::ApiError;

const USERNAME: &str = "AUTH_USERNAME";
const PASSWORD: &str = "AUTH_PASSWORD";
const PASSWORD_PREVIOUS: &str = "AUTH_PASSWORD_PREVIOUS";

/// The accepted credentials. Only digests are kept, and only digests are
/// compared, so how long a comparison takes says nothing about the password.
#[derive(Clone)]
pub struct BasicAuth {
    accepted: Vec<[u8; 32]>,
}

impl BasicAuth {
    /// `previous` is a second accepted password, so that the password can be
    /// replaced without a moment in which the client's is refused.
    pub fn new(username: &str, password: &str, previous: Option<&str>) -> Result<Self, String> {
        if username.is_empty() || password.is_empty() {
            return Err(format!("{USERNAME} and {PASSWORD} must not be empty"));
        }
        // Basic auth splits at the first colon (RFC 7617).
        if username.contains(':') {
            return Err(format!("{USERNAME} must not contain ':'"));
        }
        let accepted = std::iter::once(password)
            .chain(previous.filter(|p| !p.is_empty()))
            .map(|p| digest(format!("{username}:{p}").as_bytes()))
            .collect();
        Ok(BasicAuth { accepted })
    }

    /// Reads the credential through `var` (`std::env::var_os` in production).
    /// None set means no authentication. Anything in between is an error
    /// rather than "off": a broken Secret must not open the store.
    pub fn from_vars(
        var: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Option<Self>, String> {
        let read = |name: &str| {
            var(name)
                .map(|v| v.into_string().map_err(|_| format!("{name} is not UTF-8")))
                .transpose()
        };
        match (read(USERNAME)?, read(PASSWORD)?, read(PASSWORD_PREVIOUS)?) {
            (None, None, None) => Ok(None),
            (Some(user), Some(pass), previous) => {
                Self::new(&user, &pass, previous.as_deref()).map(Some)
            }
            _ => Err(format!("{USERNAME} and {PASSWORD} must be set together")),
        }
    }

    fn accepts(&self, header: Option<&HeaderValue>) -> bool {
        let Some((scheme, encoded)) = header
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.split_once(' '))
        else {
            return false;
        };
        if !scheme.eq_ignore_ascii_case("basic") {
            return false;
        }
        match BASE64_STANDARD.decode(encoded.trim()) {
            Ok(credentials) => self.accepted.contains(&digest(&credentials)),
            Err(_) => false,
        }
    }
}

fn digest(credentials: &[u8]) -> [u8; 32] {
    Sha256::digest(credentials).into()
}

/// Puts `auth` in front of every path of `app` except `/healthz`.
pub fn protect(app: Router, auth: BasicAuth) -> Router {
    app.layer(middleware::from_fn_with_state(Arc::new(auth), check))
}

async fn check(State(auth): State<Arc<BasicAuth>>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path == "/healthz" || auth.accepts(req.headers().get(header::AUTHORIZATION)) {
        return next.run(req).await;
    }
    tracing::warn!(
        method = %req.method(),
        path,
        credentials = req.headers().contains_key(header::AUTHORIZATION),
        "unauthenticated request refused"
    );
    (
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"docstore\", charset=\"UTF-8\""),
        )],
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "security_exception",
            "missing or wrong credentials",
        ),
    )
        .into_response()
}
