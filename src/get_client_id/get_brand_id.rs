service_sdk::macros::use_my_http_server!();
use my_http_server::{HttpContext, HttpFailResult};

pub const KV_BRAND_ID: &str = "BRAND_ID";
/// PROP25-3131: `sid` of a JWT access token, the id of the client's login (refresh session).
pub const KV_SESSION_ID: &str = "SESSION_ID";

/// PROP25-3131: the login the request came from; set only for a JWT access token.
pub trait GetSessionId {
    fn get_session_id(&self) -> Option<&str>;
}

impl GetSessionId for HttpContext {
    fn get_session_id(&self) -> Option<&str> {
        self.request
            .get_key_value(KV_SESSION_ID)
            .and_then(|value| std::str::from_utf8(value).ok())
    }
}

pub trait GetBrandId {
    fn get_brand_id(&self) -> Result<&str, HttpFailResult>;
}

impl GetBrandId for HttpContext {
    fn get_brand_id(&self) -> Result<&str, HttpFailResult> {
        if let Some(client) = self.request.get_key_value(KV_BRAND_ID) {
            let brand_id = std::str::from_utf8(client).unwrap();
            return Ok(brand_id);
        }

        Err(HttpFailResult::as_unauthorized(Some(
            "Can not get brand id Looks like request is unauthorized",
        )))
    }
}
