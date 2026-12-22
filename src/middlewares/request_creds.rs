service_sdk::macros::use_my_http_server!();

use std::sync::Arc;

use my_http_server::{RequestClaim, RequestCredentials};
use service_sdk::rust_extensions::date_time::DateTimeAsMicroseconds;

use super::SessionEntityTrait;

pub struct TradingPlatformRequestCredentials {
    pub session_entity: Arc<dyn SessionEntityTrait + Send + Sync>,
}

impl TradingPlatformRequestCredentials {
    pub fn new(session_entity: Arc<dyn SessionEntityTrait + Send + Sync>) -> Self {
        Self { session_entity }
    }
}

/// PROP25-3131: the client of a verified JWT access token.
pub struct JwtRequestCredentials {
    pub client_id: String,
}

impl RequestCredentials for JwtRequestCredentials {
    fn get_id(&self) -> &str {
        &self.client_id
    }

    fn get_claims<'s>(&'s self) -> Option<Vec<my_http_server::RequestClaim<'s>>> {
        None
    }
}

impl RequestCredentials for TradingPlatformRequestCredentials {
    fn get_id(&self) -> &str {
        &self.session_entity.get_id()
    }

    fn get_claims<'s>(&'s self) -> Option<Vec<my_http_server::RequestClaim<'s>>> {
        let claims = self.session_entity.get_claims();
        return if claims.is_empty() {
            None
        } else {
            let mapped: Vec<RequestClaim> = claims
                .iter()
                .map(|c| {
                    let expires = DateTimeAsMicroseconds {
                        unix_microseconds: c.expires.to_i64() * 1000,
                    };

                    RequestClaim {
                        allowed_ips: None,
                        expires,
                        id: &c.id,
                    }
                })
                .collect();

            Some(mapped)
        };
    }
}
