//! PROP25-3131 Access tokens as JWT, verified here without asking anyone.
//!
//! auth-rest-api signs every access token with Ed25519; a service only holds the public keys.
//! The check is strict on purpose: the algorithm is pinned (never taken from the token), the key
//! comes only from our own settings by `kid`, and a header with anything but `typ`, `alg` and
//! `kid` is refused, so no header field can make us fetch or trust another key.
//!
//! Settings are read through [`JwtSettingsProvider`] on every request, so a key rotation applies
//! without a restart. The public keys are a plain string that this code parses, not a YAML map:
//! a broken value then cannot break the settings file. A value without a single valid key does
//! not replace a working key set (one typo in the shared variable must not turn into 401 for
//! every client in every service); a value with at least one valid key applies at once, so
//! removing a compromised key is never held back.
//!
//! Outcomes are counted and reported once a minute instead of logged per request: an expired
//! token right before a refresh is routine. A suspicious rejection (see
//! [`JwtRejection::is_suspicious`]) is also logged on its own, as a Warning with the client's IP,
//! the path and the kid and sub the token claims (unverified, read only after the token was
//! refused, so they are what the sender wrote, never trusted). At most
//! MAX_SUSPICIOUS_LOGS_PER_MINUTE such lines are written per report minute; the rest are counted
//! as suppressed_suspicious_logs in the report. The token itself is never logged.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::Engine;
use jsonwebtoken::{errors::ErrorKind, Algorithm, DecodingKey, Header, Validation};
use serde::Deserialize;
use service_sdk::my_logger::{LogEventCtx, LOGGER};

const PROCESS: &str = "JwtVerifier";

/// A JWT of ours is about 400 bytes; anything far longer is not one.
const MAX_TOKEN_LEN: usize = 4096;

pub const JWT_TYPE: &str = "at+jwt";

const REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// Per report minute and process: enough to see who and from where, not enough to flood the log
/// when someone sends forged tokens in bulk.
const MAX_SUSPICIOUS_LOGS_PER_MINUTE: u32 = 20;

/// Unverified values from a refused token are cut to this length before they are logged.
const MAX_UNVERIFIED_VALUE_LEN: usize = 128;

/// The settings line is repeated this often (besides start and every change): the rollout checks
/// it from every service, and a long-running service must show it without a restart.
const SETTINGS_LINE_EVERY_REPORTS: u64 = 10;

/// What the service reads from its settings for the JWT check.
#[derive(Debug, Clone, Default)]
pub struct JwtSettings {
    /// `"<kid>=<base64 Ed25519 public key>;<kid>=<...>"`; standard or url-safe base64.
    pub public_keys: String,
    /// The expected `iss`, e.g. `prop-auth-prod`.
    pub issuer: String,
    /// The expected `aud`, e.g. `prop-client-api`.
    pub audience: String,
    /// Allowed clock difference with the issuing host for `exp` and `iat`.
    pub clock_leeway_seconds: u64,
    /// A token whose `exp - iat` is longer is refused: auth never issues such tokens.
    pub max_lifetime_seconds: u64,
}

/// Implemented by the service over its settings reader, read at use (not copied at start).
#[async_trait::async_trait]
pub trait JwtSettingsProvider: Send + Sync + 'static {
    async fn get_jwt_settings(&self) -> JwtSettings;
}

/// A token that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedJwt {
    pub client_id: String,
    pub brand_id: String,
    pub session_id: String,
    pub kid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum JwtRejection {
    Malformed,
    NotConfigured,
    UnknownKid,
    BadSignature,
    Expired,
    WrongIssuerOrAudience,
    IatInFuture,
    LifetimeTooLong,
}

impl JwtRejection {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::NotConfigured => "not_configured",
            Self::UnknownKid => "unknown_kid",
            Self::BadSignature => "bad_signature",
            Self::Expired => "expired",
            Self::WrongIssuerOrAudience => "wrong_iss_or_aud",
            Self::IatInFuture => "iat_in_future",
            Self::LifetimeTooLong => "lifetime_too_long",
        }
    }

    /// Never routine: a forged token, a key that is not deployed, or a clock that drifted.
    /// Not suspicious: an expired token (routine before a refresh), a wrong issuer or audience
    /// (the signature is ours, so it is a settings mismatch, not a forgery, and the counts show
    /// it), malformed input (mostly noise, with nothing reliable to log) and missing settings.
    pub fn is_suspicious(&self) -> bool {
        matches!(
            self,
            Self::UnknownKid | Self::BadSignature | Self::IatInFuture | Self::LifetimeTooLong
        )
    }
}

/// `iss` and `aud` as plain strings: the library also accepts arrays (any element matching), and
/// a token naming several audiences must not pass as ours.
#[derive(Deserialize)]
#[allow(dead_code)] // iss and aud are checked by the library; declared here to refuse arrays
struct Claims {
    iss: String,
    aud: String,
    sub: String,
    brand: String,
    sid: String,
    iat: u64,
    exp: u64,
}

/// Looks like a JWT (three dot-separated parts). An opaque session token never has a dot.
pub fn looks_like_jwt(token: &str) -> bool {
    token.bytes().filter(|b| *b == b'.').count() == 2
}

#[derive(Default)]
struct KeySet {
    /// The settings value the keys were last taken from (or refused).
    raw: Option<String>,
    keys: HashMap<String, DecodingKey>,
    /// kid → the key bytes (base64url): a key replaced under the same kid is a change too.
    fingerprints: BTreeMap<String, String>,
    /// What is wrong with the current settings value; repeated in the log once a minute.
    problem: Option<String>,
}

#[derive(Default)]
struct Stats {
    accepted_by_kid: HashMap<String, u64>,
    rejected: HashMap<JwtRejection, u64>,
    max_iat_skew_seconds: u64,
    suspicious_logged: u32,
    suppressed_suspicious_logs: u64,
}

impl Stats {
    /// True while this report minute still has room for a suspicious-rejection line; otherwise
    /// counts it as suppressed. The minute starts over when the report takes the stats.
    fn allow_suspicious_log(&mut self) -> bool {
        if self.suspicious_logged < MAX_SUSPICIOUS_LOGS_PER_MINUTE {
            self.suspicious_logged += 1;
            return true;
        }
        self.suppressed_suspicious_logs += 1;
        false
    }
}

/// What a suspicious rejection is logged with, apart from the request (IP, path).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SuspiciousRejection {
    reason: JwtRejection,
    kid_unverified: String,
    sub_unverified: String,
}

/// Claims read without verification, only from a token already refused.
#[derive(Deserialize)]
struct UnverifiedClaims {
    #[serde(default)]
    sub: Option<String>,
}

/// None for a rejection that is not suspicious. The kid and sub come from the library's header
/// decoding and its explicitly insecure claims decoding: whatever the sender wrote, cut short.
fn describe_suspicious(token: &str, reason: JwtRejection) -> Option<SuspiciousRejection> {
    if !reason.is_suspicious() {
        return None;
    }

    let kid_unverified = jsonwebtoken::decode_header(token)
        .ok()
        .and_then(|header| header.kid)
        .unwrap_or_default();
    let sub_unverified = jsonwebtoken::dangerous::insecure_decode_claims::<UnverifiedClaims>(token)
        .ok()
        .and_then(|claims| claims.sub)
        .unwrap_or_default();

    Some(SuspiciousRejection {
        reason,
        kid_unverified: cut(&kid_unverified),
        sub_unverified: cut(&sub_unverified),
    })
}

/// The client's IP behind Cloudflare, by the same rule as resolve_client_ip in the 9.x line:
/// the edge's own header, else the last X-Forwarded-For hop (the earlier hops are whatever the
/// client sent).
fn client_ip(ctx: &service_sdk::my_http_server::HttpContext) -> String {
    use crate::GetHeader;
    use service_sdk::my_http_server::RequestIp;

    if let Ok(from_edge) = ctx.get_header("CF-Connecting-IP") {
        let from_edge = from_edge.trim();
        if !from_edge.is_empty() {
            return from_edge.to_string();
        }
    }

    match ctx.request.get_ip() {
        RequestIp::SingleIp(ip) => ip,
        RequestIp::Forwarded(hops) => hops
            .last()
            .map(|hop| hop.trim().to_string())
            .unwrap_or_default(),
    }
}

fn cut(value: &str) -> String {
    value.chars().take(MAX_UNVERIFIED_VALUE_LEN).collect()
}

pub struct JwtVerifier {
    provider: Arc<dyn JwtSettingsProvider>,
    key_set: RwLock<KeySet>,
    stats: Mutex<Stats>,
}

impl JwtVerifier {
    pub fn new(provider: Arc<dyn JwtSettingsProvider>) -> Self {
        // With both crypto features in one binary (feature unification) the library cannot pick a
        // provider and panics on every token; fail at start instead, with a clear message.
        if jsonwebtoken::crypto::CryptoProvider::try_get_default().is_none() {
            panic!("jsonwebtoken has no crypto provider: exactly one of its features aws_lc_rs and rust_crypto must be enabled");
        }

        Self {
            provider,
            key_set: RwLock::new(KeySet::default()),
            stats: Mutex::new(Stats::default()),
        }
    }

    /// Reads the settings at once (so the key set is logged at start) and then once a minute:
    /// picks up a changed key set even without requests, repeats a settings problem until it is
    /// fixed, and reports the counts.
    pub fn start_background(self: &Arc<Self>) {
        let verifier = self.clone();
        tokio::spawn(async move {
            let mut report_no: u64 = 0;
            loop {
                let settings = verifier.provider.get_jwt_settings().await;
                let changed = verifier.apply_public_keys(&settings.public_keys);
                verifier.report(
                    &settings,
                    changed || report_no % SETTINGS_LINE_EVERY_REPORTS == 0,
                );
                report_no += 1;
                tokio::time::sleep(REPORT_INTERVAL).await;
            }
        });
    }

    pub async fn verify(&self, token: &str) -> Result<VerifiedJwt, JwtRejection> {
        let settings = self.provider.get_jwt_settings().await;
        self.apply_public_keys(&settings.public_keys);

        let result = self.verify_with(token, &settings, now_seconds());
        self.count(&result);
        result
    }

    /// [`Self::verify`] for a request: a suspicious rejection is also logged with the client's
    /// IP and the path (rate-limited, see the module docs).
    pub async fn verify_request(
        &self,
        token: &str,
        ctx: &service_sdk::my_http_server::HttpContext,
    ) -> Result<VerifiedJwt, JwtRejection> {
        let result = self.verify(token).await;

        if let Err(reason) = &result {
            if let Some(suspicious) = describe_suspicious(token, *reason) {
                if self.stats.lock().unwrap().allow_suspicious_log() {
                    LOGGER.write_warning(
                        PROCESS,
                        "Suspicious JWT rejected",
                        LogEventCtx::new()
                            .add("reason", suspicious.reason.as_str())
                            .add("ip", client_ip(ctx))
                            .add("path", ctx.request.get_path().as_str())
                            .add("kid_unverified", suspicious.kid_unverified)
                            .add("sub_unverified", suspicious.sub_unverified),
                    );
                }
            }
        }

        result
    }

    fn verify_with(
        &self,
        token: &str,
        settings: &JwtSettings,
        now: u64,
    ) -> Result<VerifiedJwt, JwtRejection> {
        // A missing lifetime would otherwise refuse every token as too long-lived.
        if settings.issuer.is_empty()
            || settings.audience.is_empty()
            || settings.max_lifetime_seconds == 0
        {
            return Err(JwtRejection::NotConfigured);
        }

        if token.len() > MAX_TOKEN_LEN {
            return Err(JwtRejection::Malformed);
        }

        let header = jsonwebtoken::decode_header(token).map_err(|_| JwtRejection::Malformed)?;
        let kid = check_header(&header)?;

        let key_set = self.key_set.read().unwrap();
        if key_set.keys.is_empty() {
            return Err(JwtRejection::NotConfigured);
        }
        let key = key_set.keys.get(kid).ok_or(JwtRejection::UnknownKid)?;

        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = settings.clock_leeway_seconds;
        validation.validate_exp = true;
        validation.validate_nbf = false;
        validation.validate_aud = true;
        validation.set_issuer(&[settings.issuer.as_str()]);
        validation.set_audience(&[settings.audience.as_str()]);
        validation.set_required_spec_claims(&["exp", "iat", "iss", "aud", "sub"]);

        let data = jsonwebtoken::decode::<Claims>(token, key, &validation).map_err(|err| {
            match err.kind() {
                ErrorKind::InvalidSignature => JwtRejection::BadSignature,
                ErrorKind::ExpiredSignature => JwtRejection::Expired,
                ErrorKind::InvalidIssuer | ErrorKind::InvalidAudience => {
                    JwtRejection::WrongIssuerOrAudience
                }
                _ => JwtRejection::Malformed,
            }
        })?;
        drop(key_set);

        let claims = data.claims;

        // The library does not look at `iat` at all.
        if claims.iat > now + settings.clock_leeway_seconds {
            self.note_iat_skew(claims.iat - now);
            return Err(JwtRejection::IatInFuture);
        }

        if claims.exp < claims.iat || claims.exp - claims.iat > settings.max_lifetime_seconds {
            return Err(JwtRejection::LifetimeTooLong);
        }

        if claims.sub.is_empty() || claims.brand.is_empty() || claims.sid.is_empty() {
            return Err(JwtRejection::Malformed);
        }

        Ok(VerifiedJwt {
            client_id: claims.sub,
            brand_id: claims.brand,
            session_id: claims.sid,
            kid: kid.to_string(),
        })
    }

    /// Takes the keys from a new settings value; see the module docs for when it is refused.
    /// Returns true when the value changed (applied or refused).
    fn apply_public_keys(&self, raw: &str) -> bool {
        if self.key_set.read().unwrap().raw.as_deref() == Some(raw) {
            return false;
        }

        let mut key_set = self.key_set.write().unwrap();
        if key_set.raw.as_deref() == Some(raw) {
            return false;
        }

        let (keys, fingerprints, invalid) = parse_public_keys(raw);
        let first_read = key_set.raw.is_none();
        key_set.raw = Some(raw.to_string());

        if keys.is_empty() {
            if raw.trim().is_empty() && key_set.keys.is_empty() {
                key_set.problem = None;
                LOGGER.write_warning(
                    PROCESS,
                    "JwtPublicKeys is empty: JWT access tokens are not accepted",
                    LogEventCtx::new(),
                );
                return true;
            }

            let old_kids: BTreeSet<String> = key_set.fingerprints.keys().cloned().collect();
            let problem = if key_set.keys.is_empty() {
                format!("JwtPublicKeys has no valid key; JWT access tokens are not accepted. {}", invalid.join("; "))
            } else {
                format!(
                    "JwtPublicKeys has no valid key; the previous keys [{}] stay in use. {}",
                    join(&old_kids),
                    invalid.join("; ")
                )
            };
            LOGGER.write_error(PROCESS, problem.clone(), LogEventCtx::new());
            key_set.problem = Some(problem);
            return true;
        }

        if !first_read && key_set.fingerprints != fingerprints {
            // Whoever can edit the variable can add or swap a key and sign any token: every
            // change after the first read is a Warning, a key replaced under the same kid too.
            let old = &key_set.fingerprints;
            let added: BTreeSet<String> =
                fingerprints.keys().filter(|k| !old.contains_key(*k)).cloned().collect();
            let removed: BTreeSet<String> =
                old.keys().filter(|k| !fingerprints.contains_key(*k)).cloned().collect();
            let replaced: BTreeSet<String> = fingerprints
                .iter()
                .filter(|(k, v)| old.get(*k).is_some_and(|old_v| old_v != *v))
                .map(|(k, _)| k.clone())
                .collect();
            LOGGER.write_warning(
                PROCESS,
                "The set of JWT public keys changed",
                LogEventCtx::new()
                    .add("added", join(&added))
                    .add("removed", join(&removed))
                    .add("replaced", join(&replaced)),
            );
        }

        key_set.keys = keys;
        key_set.fingerprints = fingerprints;
        key_set.problem = if invalid.is_empty() {
            None
        } else {
            let problem = format!("JwtPublicKeys has invalid entries, skipped: {}", invalid.join("; "));
            LOGGER.write_error(PROCESS, problem.clone(), LogEventCtx::new());
            Some(problem)
        };

        true
    }

    fn report(&self, settings: &JwtSettings, with_settings_line: bool) {
        let (kids, problem) = {
            let key_set = self.key_set.read().unwrap();
            let kids: BTreeSet<String> = key_set.keys.keys().cloned().collect();
            (kids, key_set.problem.clone())
        };

        // The rollout checks this line from every service before switching JWT on.
        if with_settings_line {
            LOGGER.write_info(
            PROCESS,
            "JWT check settings",
            LogEventCtx::new()
                .add("known_kids", join(&kids))
                .add("iss", &settings.issuer)
                .add("aud", &settings.audience)
                .add("clock_leeway_seconds", settings.clock_leeway_seconds.to_string())
                .add("max_lifetime_seconds", settings.max_lifetime_seconds.to_string()),
            );
        }

        if let Some(problem) = problem {
            LOGGER.write_error(PROCESS, problem, LogEventCtx::new());
        }

        let stats = std::mem::take(&mut *self.stats.lock().unwrap());
        if stats.accepted_by_kid.is_empty() && stats.rejected.is_empty() {
            return;
        }

        let mut ctx = LogEventCtx::new();
        for (kid, count) in &stats.accepted_by_kid {
            ctx = ctx.add(format!("accepted_{kid}"), count.to_string());
        }
        let mut suspicious = false;
        for (reason, count) in &stats.rejected {
            suspicious |= reason.is_suspicious();
            ctx = ctx.add(format!("rejected_{}", reason.as_str()), count.to_string());
        }
        if stats.max_iat_skew_seconds > 0 {
            ctx = ctx.add("max_iat_skew_seconds", stats.max_iat_skew_seconds.to_string());
        }
        if stats.suppressed_suspicious_logs > 0 {
            ctx = ctx.add(
                "suppressed_suspicious_logs",
                stats.suppressed_suspicious_logs.to_string(),
            );
        }

        if suspicious {
            LOGGER.write_warning(PROCESS, "JWT checks in the last minute", ctx);
        } else {
            LOGGER.write_info(PROCESS, "JWT checks in the last minute", ctx);
        }
    }

    fn count(&self, result: &Result<VerifiedJwt, JwtRejection>) {
        let mut stats = self.stats.lock().unwrap();
        match result {
            Ok(verified) => *stats.accepted_by_kid.entry(verified.kid.clone()).or_default() += 1,
            Err(reason) => *stats.rejected.entry(*reason).or_default() += 1,
        }
    }

    fn note_iat_skew(&self, skew_seconds: u64) {
        let mut stats = self.stats.lock().unwrap();
        stats.max_iat_skew_seconds = stats.max_iat_skew_seconds.max(skew_seconds);
    }
}

/// Only `typ`, `alg` and `kid`; returns the kid.
fn check_header(header: &Header) -> Result<&str, JwtRejection> {
    if header.alg != Algorithm::EdDSA || header.typ.as_deref() != Some(JWT_TYPE) {
        return Err(JwtRejection::Malformed);
    }

    let has_other_fields = header.cty.is_some()
        || header.jku.is_some()
        || header.jwk.is_some()
        || header.x5u.is_some()
        || header.x5c.is_some()
        || header.x5t.is_some()
        || header.x5t_s256.is_some()
        || header.crit.is_some()
        || header.enc.is_some()
        || header.zip.is_some()
        || header.url.is_some()
        || header.nonce.is_some()
        || !header.extras.inner().is_empty();

    if has_other_fields {
        return Err(JwtRejection::Malformed);
    }

    match header.kid.as_deref() {
        Some(kid) if !kid.is_empty() => Ok(kid),
        _ => Err(JwtRejection::Malformed),
    }
}

/// Parses `"<kid>=<base64 key>;..."` entry by entry; returns the valid keys and a description of
/// every invalid entry (never the key itself).
fn parse_public_keys(
    raw: &str,
) -> (HashMap<String, DecodingKey>, BTreeMap<String, String>, Vec<String>) {
    let mut keys = HashMap::new();
    let mut fingerprints = BTreeMap::new();
    let mut invalid = Vec::new();

    for (no, entry) in raw
        .split(|c| c == ';' || c == '\n')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .enumerate()
    {
        let Some((kid, key)) = entry.split_once('=') else {
            invalid.push(format!("entry {}: no '='", no + 1));
            continue;
        };
        let (kid, key) = (kid.trim(), key.trim());

        if kid.is_empty() {
            invalid.push(format!("entry {}: empty kid", no + 1));
            continue;
        }

        let Some(bytes) = decode_base64(key) else {
            invalid.push(format!("kid {kid}: not base64"));
            continue;
        };

        if bytes.len() != 32 {
            invalid.push(format!("kid {kid}: {} bytes, an Ed25519 public key has 32", bytes.len()));
            continue;
        }

        let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes);
        match DecodingKey::from_ed_components(&x) {
            Ok(decoding_key) => {
                fingerprints.insert(kid.to_string(), x.clone());
                if keys.insert(kid.to_string(), decoding_key).is_some() {
                    invalid.push(format!("kid {kid}: repeated, the last one is used"));
                }
            }
            Err(err) => invalid.push(format!("kid {kid}: {err}")),
        }
    }

    (keys, fingerprints, invalid)
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|engine| engine.decode(value).ok())
}

fn join(items: &BTreeSet<String>) -> String {
    items.iter().cloned().collect::<Vec<_>>().join(",")
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|x| x.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use jsonwebtoken::{EncodingKey, Header};
    use serde::Serialize;

    struct TestProvider;

    #[async_trait::async_trait]
    impl JwtSettingsProvider for TestProvider {
        async fn get_jwt_settings(&self) -> JwtSettings {
            JwtSettings::default()
        }
    }

    struct TestKey {
        pkcs8: Vec<u8>,
        public: Vec<u8>,
    }

    fn new_key() -> TestKey {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        TestKey {
            pkcs8: pkcs8.as_ref().to_vec(),
            public: pair.public_key().as_ref().to_vec(),
        }
    }

    fn public_entry(kid: &str, key: &TestKey) -> String {
        format!(
            "{kid}={}",
            base64::engine::general_purpose::STANDARD.encode(&key.public)
        )
    }

    fn settings(public_keys: String) -> JwtSettings {
        JwtSettings {
            public_keys,
            issuer: "prop-auth-alpha".to_string(),
            audience: "prop-client-api".to_string(),
            clock_leeway_seconds: 15,
            max_lifetime_seconds: 600,
        }
    }

    #[derive(Serialize)]
    struct TestClaims<'s> {
        iss: &'s str,
        aud: &'s str,
        sub: &'s str,
        brand: &'s str,
        sid: &'s str,
        jti: &'s str,
        iat: u64,
        exp: u64,
    }

    fn claims(now: u64) -> TestClaims<'static> {
        TestClaims {
            iss: "prop-auth-alpha",
            aud: "prop-client-api",
            sub: "client-1",
            brand: "brand-1",
            sid: "session-1",
            jti: "jti-1",
            iat: now,
            exp: now + 90,
        }
    }

    fn header(kid: &str) -> Header {
        let mut header = Header::new(Algorithm::EdDSA);
        header.typ = Some(JWT_TYPE.to_string());
        header.kid = Some(kid.to_string());
        header
    }

    fn sign<T: Serialize>(header: &Header, claims: &T, key: &TestKey) -> String {
        jsonwebtoken::encode(header, claims, &EncodingKey::from_ed_der(&key.pkcs8)).unwrap()
    }

    fn verifier_with(public_keys: &str) -> JwtVerifier {
        let verifier = JwtVerifier::new(Arc::new(TestProvider));
        let _ = verifier.apply_public_keys(public_keys);
        verifier
    }

    fn check(verifier: &JwtVerifier, settings: &JwtSettings, token: &str) -> Result<VerifiedJwt, JwtRejection> {
        verifier.verify_with(token, settings, now_seconds())
    }

    #[test]
    fn a_valid_token_is_accepted() {
        let key = new_key();
        let settings = settings(public_entry("alpha-2026-12", &key));
        let verifier = verifier_with(&settings.public_keys);

        let token = sign(&header("alpha-2026-12"), &claims(now_seconds()), &key);

        assert!(looks_like_jwt(&token));
        assert_eq!(
            check(&verifier, &settings, &token),
            Ok(VerifiedJwt {
                client_id: "client-1".to_string(),
                brand_id: "brand-1".to_string(),
                session_id: "session-1".to_string(),
                kid: "alpha-2026-12".to_string(),
            })
        );
    }

    #[test]
    fn hs256_signed_with_the_public_key_is_refused() {
        let key = new_key();
        let settings = settings(public_entry("k", &key));
        let verifier = verifier_with(&settings.public_keys);

        let mut header = Header::new(Algorithm::HS256);
        header.typ = Some(JWT_TYPE.to_string());
        header.kid = Some("k".to_string());
        let token = jsonwebtoken::encode(
            &header,
            &claims(now_seconds()),
            &EncodingKey::from_secret(&key.public).unwrap(),
        )
        .unwrap();

        assert_eq!(check(&verifier, &settings, &token), Err(JwtRejection::Malformed));
    }

    #[test]
    fn a_header_with_other_fields_or_type_is_refused() {
        let key = new_key();
        let settings = settings(public_entry("k", &key));
        let verifier = verifier_with(&settings.public_keys);
        let now = now_seconds();

        let mut plain_jwt = header("k");
        plain_jwt.typ = Some("JWT".to_string());
        assert_eq!(
            check(&verifier, &settings, &sign(&plain_jwt, &claims(now), &key)),
            Err(JwtRejection::Malformed)
        );

        let mut with_jku = header("k");
        with_jku.jku = Some("https://evil.example/keys".to_string());
        assert_eq!(
            check(&verifier, &settings, &sign(&with_jku, &claims(now), &key)),
            Err(JwtRejection::Malformed)
        );

        let mut with_extra = header("k");
        with_extra.extras.insert("b64", false);
        assert_eq!(
            check(&verifier, &settings, &sign(&with_extra, &claims(now), &key)),
            Err(JwtRejection::Malformed)
        );
    }

    #[test]
    fn unknown_kid_and_foreign_key_are_refused() {
        let key = new_key();
        let other = new_key();
        let settings = settings(public_entry("k", &key));
        let verifier = verifier_with(&settings.public_keys);
        let now = now_seconds();

        assert_eq!(
            check(&verifier, &settings, &sign(&header("other"), &claims(now), &key)),
            Err(JwtRejection::UnknownKid)
        );
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &claims(now), &other)),
            Err(JwtRejection::BadSignature)
        );
    }

    #[test]
    fn time_checks() {
        let key = new_key();
        let settings = settings(public_entry("k", &key));
        let verifier = verifier_with(&settings.public_keys);
        let now = now_seconds();

        let mut expired_within_leeway = claims(now - 100);
        expired_within_leeway.exp = now - 10;
        assert!(check(&verifier, &settings, &sign(&header("k"), &expired_within_leeway, &key)).is_ok());

        let mut expired = claims(now - 200);
        expired.exp = now - 30;
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &expired, &key)),
            Err(JwtRejection::Expired)
        );

        let future = claims(now + 60);
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &future, &key)),
            Err(JwtRejection::IatInFuture)
        );

        let mut ten_years = claims(now);
        ten_years.exp = now + 10 * 365 * 24 * 3600;
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &ten_years, &key)),
            Err(JwtRejection::LifetimeTooLong)
        );
    }

    #[test]
    fn issuer_audience_and_claims_are_checked() {
        let key = new_key();
        let settings = settings(public_entry("k", &key));
        let verifier = verifier_with(&settings.public_keys);
        let now = now_seconds();

        let mut prod_token = claims(now);
        prod_token.iss = "prop-auth-prod";
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &prod_token, &key)),
            Err(JwtRejection::WrongIssuerOrAudience)
        );

        #[derive(Serialize)]
        struct ArrayAudience<'s> {
            iss: &'s str,
            aud: Vec<&'s str>,
            sub: &'s str,
            brand: &'s str,
            sid: &'s str,
            iat: u64,
            exp: u64,
        }
        let several_audiences = ArrayAudience {
            iss: "prop-auth-alpha",
            aud: vec!["backoffice", "prop-client-api"],
            sub: "admin-1",
            brand: "b",
            sid: "s",
            iat: now,
            exp: now + 90,
        };
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &several_audiences, &key)),
            Err(JwtRejection::Malformed)
        );

        let mut other_audience = claims(now);
        other_audience.aud = "backoffice";
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &other_audience, &key)),
            Err(JwtRejection::WrongIssuerOrAudience)
        );

        let mut no_session = claims(now);
        no_session.sid = "";
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &no_session, &key)),
            Err(JwtRejection::Malformed)
        );

        #[derive(Serialize)]
        struct WithoutSid<'s> {
            iss: &'s str,
            aud: &'s str,
            sub: &'s str,
            brand: &'s str,
            iat: u64,
            exp: u64,
        }
        let without_sid = WithoutSid {
            iss: "prop-auth-alpha",
            aud: "prop-client-api",
            sub: "c",
            brand: "b",
            iat: now,
            exp: now + 90,
        };
        assert_eq!(
            check(&verifier, &settings, &sign(&header("k"), &without_sid, &key)),
            Err(JwtRejection::Malformed)
        );
    }

    #[test]
    fn missing_settings_mean_not_configured() {
        let key = new_key();
        let token = sign(&header("k"), &claims(now_seconds()), &key);

        let no_keys = settings(String::new());
        assert_eq!(
            check(&verifier_with(""), &no_keys, &token),
            Err(JwtRejection::NotConfigured)
        );

        let mut no_issuer = settings(public_entry("k", &key));
        no_issuer.issuer = String::new();
        assert_eq!(
            check(&verifier_with(&no_issuer.public_keys), &no_issuer, &token),
            Err(JwtRejection::NotConfigured)
        );

        let mut no_lifetime = settings(public_entry("k", &key));
        no_lifetime.max_lifetime_seconds = 0;
        assert_eq!(
            check(&verifier_with(&no_lifetime.public_keys), &no_lifetime, &token),
            Err(JwtRejection::NotConfigured)
        );
    }

    #[test]
    fn a_broken_value_keeps_the_working_keys_and_a_removal_applies() {
        let old = new_key();
        let new = new_key();
        let now = now_seconds();
        let both = format!("{};{}", public_entry("old", &old), public_entry("new", &new));
        let s = settings(both.clone());
        let verifier = verifier_with(&both);
        let old_token = sign(&header("old"), &claims(now), &old);
        let new_token = sign(&header("new"), &claims(now), &new);

        // A typo: no valid key at all → the working keys stay.
        let _ = verifier.apply_public_keys("old=@@@;new");
        assert!(check(&verifier, &s, &old_token).is_ok());
        assert!(check(&verifier, &s, &new_token).is_ok());

        // Emptied by mistake → the working keys stay as well.
        let _ = verifier.apply_public_keys("");
        assert!(check(&verifier, &s, &old_token).is_ok());

        // A key swapped under the same kid applies (and is a change, logged as a Warning).
        let attacker = new_key();
        assert!(verifier.apply_public_keys(&format!("{};{}", public_entry("old", &attacker), public_entry("new", &new))));
        assert_eq!(check(&verifier, &s, &old_token), Err(JwtRejection::BadSignature));

        // Emergency rotation: the old key is removed and that applies at once.
        let _ = verifier.apply_public_keys(&public_entry("new", &new));
        assert_eq!(check(&verifier, &s, &old_token), Err(JwtRejection::UnknownKid));
        assert!(check(&verifier, &s, &new_token).is_ok());
    }

    #[test]
    fn public_keys_are_parsed_entry_by_entry() {
        let key = new_key();
        let url_safe = format!(
            "k2={}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&key.public)
        );
        let raw = format!("{}; {} ;bad;k3=AAAA;=x", public_entry("k1", &key), url_safe);

        let (keys, fingerprints, invalid) = parse_public_keys(&raw);
        assert_eq!(fingerprints.len(), 2);

        assert_eq!(keys.len(), 2);
        assert!(keys.contains_key("k1") && keys.contains_key("k2"));
        assert_eq!(invalid.len(), 3, "{invalid:?}");
    }

    #[test]
    fn an_opaque_token_does_not_look_like_a_jwt() {
        assert!(!looks_like_jwt("6f1c2d6e-2d0b-4b9e-9a51-0f6b1f3c2a10"));
        assert!(looks_like_jwt("a.b.c"));
        assert!(!looks_like_jwt("a.b.c.d"));
    }

    #[test]
    fn suspicious_logs_are_limited_per_minute_and_the_rest_counted() {
        let mut stats = Stats::default();
        for _ in 0..MAX_SUSPICIOUS_LOGS_PER_MINUTE {
            assert!(stats.allow_suspicious_log());
        }
        assert!(!stats.allow_suspicious_log());
        assert!(!stats.allow_suspicious_log());
        assert_eq!(stats.suppressed_suspicious_logs, 2);

        // The report takes the stats once a minute: the next minute starts over.
        let mut next_minute = Stats::default();
        assert!(next_minute.allow_suspicious_log());
        assert_eq!(next_minute.suppressed_suspicious_logs, 0);
    }

    #[test]
    fn a_suspicious_rejection_is_described_with_the_claimed_kid_and_sub() {
        let key = new_key();
        let token = sign(&header("forged-kid"), &claims(now_seconds()), &key);

        let described = describe_suspicious(&token, JwtRejection::UnknownKid).unwrap();
        assert_eq!(described.reason, JwtRejection::UnknownKid);
        assert_eq!(described.kid_unverified, "forged-kid");
        assert_eq!(described.sub_unverified, "client-1");
        assert!(!format!("{described:?}").contains(&token));
    }

    #[test]
    fn routine_rejections_are_not_described() {
        let key = new_key();
        let token = sign(&header("k"), &claims(now_seconds() - 200), &key);
        for reason in [
            JwtRejection::Expired,
            JwtRejection::WrongIssuerOrAudience,
            JwtRejection::Malformed,
            JwtRejection::NotConfigured,
        ] {
            assert!(describe_suspicious(&token, reason).is_none());
        }
    }

    #[test]
    fn unverified_values_are_cut_and_garbage_gives_empty_values() {
        let key = new_key();
        let long_kid = "k".repeat(1000);
        let token = sign(&header(&long_kid), &claims(now_seconds()), &key);
        let described = describe_suspicious(&token, JwtRejection::BadSignature).unwrap();
        assert_eq!(described.kid_unverified.len(), MAX_UNVERIFIED_VALUE_LEN);

        let described = describe_suspicious("not.a.jwt", JwtRejection::BadSignature).unwrap();
        assert_eq!(described.kid_unverified, "");
        assert_eq!(described.sub_unverified, "");
    }
}
