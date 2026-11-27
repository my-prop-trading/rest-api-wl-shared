service_sdk::macros::use_my_http_server!();
use my_http_server::{HttpContext, RequestIp};

use super::{ClientCtx, HEADER_CF_IP_COUNTRY, HEADER_USER_AGENT};

const HEADER_CF_CONNECTING_IP: &str = "CF-Connecting-IP";

/// Cloudflare's `CF-IPCountry` for an unresolvable address and for Tor; neither is a country.
const UNRESOLVED_COUNTRIES: [&str; 2] = ["XX", "T1"];

/// Browser and network a client request came from; a value the request lacks stays empty.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClientRequestInfo {
    pub browser_id: String,
    pub ip: String,
    pub user_agent: String,
    /// ISO-3166 alpha-2 of `ip`.
    pub country: String,
}

impl ClientRequestInfo {
    pub fn from_request(ctx: &HttpContext) -> Self {
        Self {
            browser_id: ClientCtx::from_request(ctx).browser_id,
            ip: resolve_client_ip(ctx),
            user_agent: header_value(ctx, HEADER_USER_AGENT).unwrap_or_default(),
            country: resolve_country(ctx),
        }
    }
}

/// IP of the client behind Cloudflare: the edge's own header, else the last `X-Forwarded-For` hop,
/// since the earlier hops are whatever the client sent.
pub fn resolve_client_ip(ctx: &HttpContext) -> String {
    if let Some(from_edge) = header_value(ctx, HEADER_CF_CONNECTING_IP) {
        return from_edge;
    }

    match ctx.request.get_ip() {
        RequestIp::SingleIp(ip) => ip,
        RequestIp::Forwarded(hops) => hops
            .last()
            .map(|hop| hop.trim().to_string())
            .unwrap_or_default(),
    }
}

/// ISO-3166 alpha-2 country of the request IP by Cloudflare; empty when unresolved.
pub fn resolve_country(ctx: &HttpContext) -> String {
    header_value(ctx, HEADER_CF_IP_COUNTRY)
        .filter(|country| !UNRESOLVED_COUNTRIES.contains(&country.to_uppercase().as_str()))
        .unwrap_or_default()
}

fn header_value(ctx: &HttpContext, name: &'static str) -> Option<String> {
    let value = ctx
        .request
        .get_headers()
        .try_get_case_insensitive(name)?
        .as_str()
        .ok()?
        .trim();

    (!value.is_empty()).then(|| value.to_string())
}
