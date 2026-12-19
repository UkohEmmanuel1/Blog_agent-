//! Local-development identity shim.
//! Authentication is intentionally disabled for the ATLAS local prototype.
//! NEVER expose this API to the public internet or deploy this configuration.

use axum::{
    body::Body,
    middleware::Next,
    response::Response,
    http::Request,
};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub id: Uuid,
    pub email: Option<String>,
}

pub async fn require_auth(mut request: Request<Body>, next: Next) -> Response {
    // Stable local identity so existing ownership and foreign-key relationships work.
    request.extensions_mut().insert(AuthenticatedUser {
        id: Uuid::from_u128(1),
        email: Some("local@atlas.test".to_owned()),
    });
    next.run(request).await
}
