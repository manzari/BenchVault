//! Bearer-token gate in front of the MCP endpoint. Host and Origin checks are rmcp's own
//! (configured in `mod.rs`).

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use sha2::{Digest, Sha256};

type TokenDigest = Arc<[u8; 32]>;

pub(super) fn require_token(router: Router, token: &str) -> Router {
    let expected: TokenDigest = Arc::new(digest(token));
    router.layer(middleware::from_fn_with_state(expected, check))
}

async fn check(State(expected): State<TokenDigest>, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer)
        .is_some_and(|t| ct_eq(&digest(t), &expected));
    if !ok {
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, "Bearer")], "Unauthorized")
            .into_response();
    }
    next.run(req).await
}

fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

fn digest(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

/// Compares fixed-size digests without an early exit.
fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let diff = a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::{bearer, ct_eq, digest};

    #[test]
    fn parses_bearer_header() {
        assert_eq!(bearer("Bearer abc"), Some("abc"));
        assert_eq!(bearer("bearer  abc "), Some("abc"));
        assert_eq!(bearer("Bearer "), None);
        assert_eq!(bearer("Basic abc"), None);
        assert_eq!(bearer("Bearerabc"), None);
    }

    #[test]
    fn compares_digests() {
        assert!(ct_eq(&digest("t0k3n"), &digest("t0k3n")));
        assert!(!ct_eq(&digest("t0k3n"), &digest("t0k3m")));
        assert!(!ct_eq(&digest(""), &digest("t0k3n")));
    }
}
