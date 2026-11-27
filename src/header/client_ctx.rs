use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use uuid::Uuid;

service_sdk::macros::use_my_http_server!();
use my_http_server::HttpContext;

/// Header the client area sends with every API request:
/// `base64url("<format version>|<browser id>|<device fingerprint>")`, unpadded.
pub const HEADER_CLIENT_CTX: &str = "X-Client-Ctx";

/// Header format version this parser reads; any other version is ignored.
const FORMAT_VERSION: &str = "1";
const SEPARATOR: char = '|';
const BASE64_PADDING: char = '=';

/// What the client area reports about the browser it runs in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClientCtx {
    /// Persistent ID of the browser, a lowercase hyphenated UUID; empty when unknown.
    pub browser_id: String,
}

impl ClientCtx {
    /// Reads the client context of a request; an absent or unreadable header gives an empty one.
    pub fn from_request(ctx: &HttpContext) -> Self {
        let Some(header) = ctx
            .request
            .get_headers()
            .try_get_case_insensitive(HEADER_CLIENT_CTX)
        else {
            return Self::default();
        };

        match std::str::from_utf8(header.value) {
            Ok(value) => Self::parse(value),
            Err(_) => Self::default(),
        }
    }

    /// Parses a header value; a malformed value or an unknown format version gives an empty context.
    pub fn parse(value: &str) -> Self {
        let encoded = value.trim().trim_end_matches(BASE64_PADDING);
        let Ok(decoded) = URL_SAFE_NO_PAD.decode(encoded) else {
            return Self::default();
        };
        let Ok(decoded) = String::from_utf8(decoded) else {
            return Self::default();
        };

        let mut parts = decoded.split(SEPARATOR);
        if parts.next() != Some(FORMAT_VERSION) {
            return Self::default();
        }

        let browser_id = parts
            .next()
            .and_then(|id| Uuid::parse_str(id).ok())
            .map(|id| id.hyphenated().to_string())
            .unwrap_or_default();

        Self { browser_id }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BROWSER_ID: &str = "11111111-2222-4333-8444-555555555555";

    #[test]
    fn reads_the_browser_id() {
        let ctx = ClientCtx::parse("MXwxMTExMTExMS0yMjIyLTQzMzMtODQ0NC01NTU1NTU1NTU1NTV8");
        assert_eq!(ctx.browser_id, BROWSER_ID);
    }

    #[test]
    fn ignores_the_device_fingerprint_part() {
        let ctx =
            ClientCtx::parse("MXwxMTExMTExMS0yMjIyLTQzMzMtODQ0NC01NTU1NTU1NTU1NTV8ZnAtMTIz");
        assert_eq!(ctx.browser_id, BROWSER_ID);
    }

    #[test]
    fn accepts_padding_and_normalises_case() {
        let ctx = ClientCtx::parse("MXwxMTExMTExMS0yMjIyLTQzMzMtODQ0NC1BQUFBQUFBQUFBQUF8==");
        assert_eq!(ctx.browser_id, "11111111-2222-4333-8444-aaaaaaaaaaaa");
    }

    #[test]
    fn unreadable_values_give_an_empty_context() {
        let unknown_version = "MnwxMTExMTExMS0yMjIyLTQzMzMtODQ0NC01NTU1NTU1NTU1NTV8";
        let not_a_uuid = "MXxhYmN8ZGVmfA";
        for value in [unknown_version, not_a_uuid, "", "not base64!"] {
            assert_eq!(ClientCtx::parse(value), ClientCtx::default(), "{value}");
        }
    }
}
