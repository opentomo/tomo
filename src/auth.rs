use std::time::{Duration, Instant};

use axum::http::Method;
use jsonwebtoken::{
    decode, decode_header,
    jwk::{Jwk, JwkSet},
    Algorithm, DecodingKey, Validation,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Read = 1,
    Annotate = 2,
    Admin = 3,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Annotate => "annotate",
            Self::Admin => "admin",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read" | "reader" | "viewer" => Ok(Self::Read),
            "annotate" | "annotator" | "curator" => Ok(Self::Annotate),
            "admin" | "administrator" => Ok(Self::Admin),
            other => Err(format!(
                "invalid role {other:?}: expected read, annotate, or admin"
            )),
        }
    }

    pub fn satisfies(self, required: Role) -> bool {
        self >= required
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    pub role: Role,
    pub actor_fingerprint: Option<String>,
    pub auth_enabled: bool,
}

/// Compares bearer tokens in fixed time via SHA-256 digest folding.
pub fn constant_time_token_eq(expected: &str, candidate: &str) -> bool {
    let a = Sha256::digest(expected.as_bytes());
    let b = Sha256::digest(candidate.as_bytes());
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0 && expected.len() == candidate.len()
}

/// Computes a non-reversible audit identifier (`tok:<12-hex>`) from a bearer token.
pub fn token_fingerprint(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tomo-audit-actor:");
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    format!(
        "tok:{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

/// Evaluates `candidate` against all configured token tiers without short-circuiting.
/// Returns the highest matched `Role` (`Admin > Annotate > Read`) if any token matches.
pub fn authenticate_token(
    candidate: &str,
    legacy_admin: Option<&str>,
    read_tokens: &[String],
    annotate_tokens: &[String],
    admin_tokens: &[String],
) -> Option<Role> {
    let mut matched: Option<Role> = None;

    let mut check = |expected: &str, role: Role| {
        let trimmed = expected.trim();
        if !trimmed.is_empty() && constant_time_token_eq(trimmed, candidate) {
            matched = Some(match matched {
                Some(prev) if prev > role => prev,
                _ => role,
            });
        }
    };

    if let Some(tok) = legacy_admin {
        check(tok, Role::Admin);
    }
    for tok in admin_tokens {
        check(tok, Role::Admin);
    }
    for tok in annotate_tokens {
        check(tok, Role::Annotate);
    }
    for tok in read_tokens {
        check(tok, Role::Read);
    }

    matched
}

/// Determines the minimum required `Role` for an HTTP request path + method (default-deny).
pub fn required_role_for_request(method: &Method, path: &str) -> Role {
    if *method == Method::OPTIONS {
        return Role::Read;
    }

    if path == "/api/audit"
        || path == "/api/deid/preview"
        || path == "/api/webhooks"
        || path.starts_with("/api/webhooks/")
        || path == "/api/gateway/spool/flush"
        || path == "/api/gateway/calling-aes"
        || path == "/api/gateway/peers"
        || (path.starts_with("/api/gateway/peers/")
            && !(*method == Method::GET && path.ends_with("/policy")))
        || (path.starts_with("/api/gateway/outbound/") && path.ends_with("/retry"))
        || path.starts_with("/api/maintenance/")
        || path.starts_with("/api/ingest/")
        || path == "/api/cache/invalidate"
        || (path.starts_with("/api/jobs/") && path.ends_with("/cancel"))
        || *method == Method::DELETE
    {
        return Role::Admin;
    }

    if path == "/api/tags/bulk"
        || (*method == Method::POST && path == "/api/sql/saved")
        || (*method == Method::POST && path == "/api/gateway/outbound")
        || (path.starts_with("/api/studies/")
            && (path.ends_with("/tags")
                || path.ends_with("/measurements/sr")
                || path.ends_with("/segmentations/nifti")
                || path.ends_with("/inference")
                || (*method == Method::POST && path.ends_with("/presentation-states"))
                || (*method == Method::POST && path.ends_with("/rtstructs"))
                || (*method == Method::POST && path.ends_with("/documents/pdf"))
                || (*method == Method::POST && path.ends_with("/key-objects"))
                || (*method == Method::POST && path.ends_with("/secondary-capture"))
                || path.ends_with("/route")
                || path.ends_with("/prefetch")))
        || (*method == Method::POST
            && (path == "/dicomweb/studies"
                || path
                    .strip_prefix("/dicomweb/studies/")
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))))
        || ((path == "/dicomweb/workitems"
            || path.starts_with("/dicomweb/workitems/")
            || path == "/api/workitems"
            || path.starts_with("/api/workitems/")
            || path == "/fhir/Task"
            || path.starts_with("/fhir/Task/"))
            && (*method == Method::POST || *method == Method::PUT))
    {
        return Role::Annotate;
    }

    if path == "/api/search"
        || path == "/api/search/by-image"
        || path == "/api/sql"
        || path == "/api/gateway/mwl/query"
        || *method == Method::GET
        || *method == Method::HEAD
    {
        return Role::Read;
    }

    Role::Admin
}

/// Asymmetric signature algorithms accepted for OIDC ID / access JWTs.
/// Symmetric HMAC (`HS*`) and `none` are rejected to prevent key-confusion attacks.
pub const ALLOWED_OIDC_ALGS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

const JWKS_MISSING_KID_REFRESH_COOLDOWN: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcConfig {
    pub issuer: String,
    pub audience: Option<String>,
    pub jwks_url: Option<String>,
    pub role_claim: String,
    pub default_role: Option<Role>,
    pub jwks_cache_ttl_secs: u64,
    pub tenant_claim: Option<String>,
    pub expected_tenant: Option<String>,
}

impl OidcConfig {
    pub fn new(issuer: impl Into<String>) -> Self {
        Self {
            issuer: issuer.into(),
            audience: None,
            jwks_url: None,
            role_claim: "roles".to_string(),
            default_role: None,
            jwks_cache_ttl_secs: 300,
            tenant_claim: None,
            expected_tenant: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OidcAuthError {
    #[error("{0}")]
    InvalidToken(String),
    #[error("OIDC token missing recognized role claim")]
    MissingRole { actor_fingerprint: String },
    #[error("OIDC token tenant claim mismatch")]
    TenantMismatch {
        actor_fingerprint: String,
        expected: String,
        actual: Option<String>,
    },
}

/// Computes a non-reversible audit identifier (`oidc:<12-hex>`) from an OIDC issuer + subject.
pub fn oidc_actor_fingerprint(issuer: &str, subject: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"tomo-oidc-actor:");
    hasher.update(issuer.trim().as_bytes());
    hasher.update([0u8]);
    hasher.update(subject.trim().as_bytes());
    let digest = hasher.finalize();
    format!(
        "oidc:{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

/// Parses an OIDC role claim string, stripping optional `tomo:` namespace.
pub fn parse_oidc_role_value(raw: &str) -> Option<Role> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("tomo:") {
        &trimmed[5..]
    } else {
        trimmed
    };
    Role::parse(stripped).ok()
}

fn highest_role(prev: Option<Role>, next: Option<Role>) -> Option<Role> {
    match (prev, next) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Resolves the highest `Role` (`Admin > Annotate > Read`) carried by `role_claim` inside JWT claims.
/// Checks exact top-level keys first (supporting namespaced URL keys like `https://example.org/roles`),
/// then walks dotted paths (e.g. `realm_access.roles`). Falls back to `default_role` if none match.
pub fn extract_oidc_role(
    claims: &serde_json::Value,
    role_claim: &str,
    default_role: Option<Role>,
) -> Option<Role> {
    let claim_path = role_claim.trim();
    let claim_val = if claim_path.is_empty() {
        None
    } else if let Some(direct) = claims.get(claim_path) {
        Some(direct)
    } else {
        let mut cursor = claims;
        let mut found = true;
        for segment in claim_path.split('.') {
            if let Some(next) = cursor.get(segment) {
                cursor = next;
            } else {
                found = false;
                break;
            }
        }
        found.then_some(cursor)
    };

    let mut matched: Option<Role> = None;
    match claim_val {
        Some(serde_json::Value::String(s)) => {
            for token in s.split(|c: char| c.is_ascii_whitespace() || c == ',') {
                matched = highest_role(matched, parse_oidc_role_value(token));
            }
        }
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    matched = highest_role(matched, parse_oidc_role_value(s));
                }
            }
        }
        _ => {}
    }

    matched.or(default_role)
}

fn lookup_claim_value<'a>(
    claims: &'a serde_json::Value,
    claim_path: &str,
) -> Option<&'a serde_json::Value> {
    let trimmed = claim_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(direct) = claims.get(trimmed) {
        return Some(direct);
    }
    let mut cursor = claims;
    for segment in trimmed.split('.') {
        cursor = cursor.get(segment)?;
    }
    Some(cursor)
}

fn claim_value_as_string(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Extracts a tenant identifier from OIDC JWT claims.
/// Uses `tenant_claim` (top-level key first, then dotted path) if specified, or falls back
/// to `tenant_slug` then `tenant_id`.
pub fn extract_oidc_tenant(
    claims: &serde_json::Value,
    tenant_claim: Option<&str>,
) -> Option<String> {
    if let Some(path) = tenant_claim.map(str::trim).filter(|s| !s.is_empty()) {
        return lookup_claim_value(claims, path).and_then(claim_value_as_string);
    }
    for key in ["tenant_slug", "tenant_id"] {
        if let Some(found) = lookup_claim_value(claims, key).and_then(claim_value_as_string) {
            return Some(found);
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct OidcDiscoveryDoc {
    jwks_uri: String,
}

#[derive(Debug, Clone)]
struct CachedJwks {
    jwks: JwkSet,
    fetched_at: Instant,
}

#[derive(Debug)]
pub struct OidcVerifier {
    config: OidcConfig,
    client: reqwest::Client,
    static_jwks: Option<JwkSet>,
    cache: RwLock<Option<CachedJwks>>,
}

impl OidcVerifier {
    pub fn new(config: OidcConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP client should initialize");
        Self {
            config,
            client,
            static_jwks: None,
            cache: RwLock::new(None),
        }
    }

    pub fn with_static_jwks(config: OidcConfig, jwks: JwkSet) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP client should initialize");
        Self {
            config,
            client,
            static_jwks: Some(jwks),
            cache: RwLock::new(None),
        }
    }

    async fn fetch_jwks_from_network(&self) -> Result<JwkSet, String> {
        let jwks_url = if let Some(url) = &self.config.jwks_url {
            url.clone()
        } else {
            let discovery_url = format!(
                "{}/.well-known/openid-configuration",
                self.config.issuer.trim_end_matches('/')
            );
            let resp = self
                .client
                .get(&discovery_url)
                .send()
                .await
                .map_err(|e| format!("OIDC discovery request failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!(
                    "OIDC discovery returned HTTP {}",
                    resp.status().as_u16()
                ));
            }
            let doc: OidcDiscoveryDoc = resp
                .json()
                .await
                .map_err(|e| format!("invalid OIDC discovery document: {e}"))?;
            doc.jwks_uri
        };

        let resp = self
            .client
            .get(&jwks_url)
            .send()
            .await
            .map_err(|e| format!("JWKS fetch failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "JWKS endpoint returned HTTP {}",
                resp.status().as_u16()
            ));
        }
        resp.json::<JwkSet>()
            .await
            .map_err(|e| format!("invalid JWKS JSON: {e}"))
    }

    async fn current_jwks(&self, force_refresh: bool) -> Result<(JwkSet, bool), String> {
        if let Some(static_jwks) = &self.static_jwks {
            return Ok((static_jwks.clone(), false));
        }

        let ttl = Duration::from_secs(self.config.jwks_cache_ttl_secs);
        if !force_refresh {
            let guard = self.cache.read().await;
            if let Some(cached) = &*guard {
                if cached.fetched_at.elapsed() < ttl {
                    return Ok((cached.jwks.clone(), true));
                }
            }
        } else {
            let guard = self.cache.read().await;
            if let Some(cached) = &*guard {
                if cached.fetched_at.elapsed() < JWKS_MISSING_KID_REFRESH_COOLDOWN {
                    return Ok((cached.jwks.clone(), false));
                }
            }
        }

        let fetched = self.fetch_jwks_from_network().await?;
        let mut guard = self.cache.write().await;
        *guard = Some(CachedJwks {
            jwks: fetched.clone(),
            fetched_at: Instant::now(),
        });
        Ok((fetched, false))
    }

    fn build_validation(&self, alg: Algorithm) -> Validation {
        let mut validation = Validation::new(alg);
        validation.algorithms = vec![alg];
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.set_issuer(&[&self.config.issuer]);
        if let Some(aud) = &self.config.audience {
            validation.validate_aud = true;
            validation.set_audience(&[aud]);
        } else {
            validation.validate_aud = false;
        }
        validation
    }

    fn decode_with_jwk(
        token: &str,
        jwk: &Jwk,
        validation: &Validation,
    ) -> Result<serde_json::Value, String> {
        let key = DecodingKey::from_jwk(jwk).map_err(|e| format!("invalid JWK key: {e}"))?;
        decode::<serde_json::Value>(token, &key, validation)
            .map(|data| data.claims)
            .map_err(|e| format!("JWT verification failed: {e}"))
    }

    pub async fn verify_token(&self, token: &str) -> Result<(Role, String), OidcAuthError> {
        let header = decode_header(token)
            .map_err(|e| OidcAuthError::InvalidToken(format!("malformed JWT header: {e}")))?;

        if !ALLOWED_OIDC_ALGS.contains(&header.alg) {
            return Err(OidcAuthError::InvalidToken(format!(
                "unsupported OIDC JWT algorithm {:?}",
                header.alg
            )));
        }

        let (mut jwks, from_cache) = self
            .current_jwks(false)
            .await
            .map_err(OidcAuthError::InvalidToken)?;

        let validation = self.build_validation(header.alg);

        let claims = if let Some(kid) = header.kid.as_deref() {
            let found = if let Some(jwk) = jwks.find(kid) {
                Some(jwk.clone())
            } else if from_cache && self.static_jwks.is_none() {
                let (refreshed, _) = self
                    .current_jwks(true)
                    .await
                    .map_err(OidcAuthError::InvalidToken)?;
                jwks = refreshed;
                jwks.find(kid).cloned()
            } else {
                None
            };

            let jwk = found.ok_or_else(|| {
                OidcAuthError::InvalidToken(format!("no matching JWK for kid {kid:?}"))
            })?;
            Self::decode_with_jwk(token, &jwk, &validation).map_err(OidcAuthError::InvalidToken)?
        } else {
            let mut decoded = None;
            let mut last_err = "no JWK in JWKS verified token".to_string();
            for jwk in &jwks.keys {
                match Self::decode_with_jwk(token, jwk, &validation) {
                    Ok(c) => {
                        decoded = Some(c);
                        break;
                    }
                    Err(e) => last_err = e,
                }
            }
            decoded.ok_or(OidcAuthError::InvalidToken(last_err))?
        };

        let subject = claims
            .get("sub")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown");
        let actor_fingerprint = oidc_actor_fingerprint(&self.config.issuer, subject);

        if let Some(expected) = self
            .config
            .expected_tenant
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let actual = extract_oidc_tenant(&claims, self.config.tenant_claim.as_deref());
            if actual.as_deref() != Some(expected) {
                return Err(OidcAuthError::TenantMismatch {
                    actor_fingerprint,
                    expected: expected.to_string(),
                    actual,
                });
            }
        }

        let Some(role) =
            extract_oidc_role(&claims, &self.config.role_claim, self.config.default_role)
        else {
            return Err(OidcAuthError::MissingRole { actor_fingerprint });
        };

        Ok((role, actor_fingerprint))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_oidc_role_handles_nested_and_namespaced_claims() {
        let claims = serde_json::json!({
            "realm_access": { "roles": ["default-roles-prod", "tomo:annotate", "viewer"] },
            "https://opentomo.dev/roles": "admin",
            "scope": "openid profile tomo:read"
        });
        assert_eq!(
            extract_oidc_role(&claims, "realm_access.roles", None),
            Some(Role::Annotate)
        );
        assert_eq!(
            extract_oidc_role(&claims, "https://opentomo.dev/roles", None),
            Some(Role::Admin)
        );
        assert_eq!(extract_oidc_role(&claims, "scope", None), Some(Role::Read));
        assert_eq!(
            extract_oidc_role(&claims, "missing.claim", Some(Role::Read)),
            Some(Role::Read)
        );
        assert_eq!(extract_oidc_role(&claims, "missing.claim", None), None);
    }

    #[test]
    fn parse_oidc_role_value_strips_prefixes_and_ignores_unknown() {
        assert_eq!(parse_oidc_role_value("TOMO:Admin"), Some(Role::Admin));
        assert_eq!(parse_oidc_role_value("tomo:curator"), Some(Role::Annotate));
        assert_eq!(parse_oidc_role_value("offline_access"), None);
    }

    #[test]
    fn oidc_actor_fingerprint_is_deterministic_and_non_reversible() {
        let a = oidc_actor_fingerprint("https://idp.example.org", "user-123");
        let b = oidc_actor_fingerprint("https://idp.example.org", "user-123");
        let c = oidc_actor_fingerprint("https://idp.example.org", "user-456");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("oidc:"));
        assert_eq!(a.len(), 17);
    }

    #[test]
    fn extract_oidc_tenant_supports_custom_nested_namespaced_and_default_claims() {
        let nested = serde_json::json!({
            "org": { "tenant": "east-clinic" },
            "https://idp.example.org/tenant_slug": "west-clinic",
            "tenant_id": "fallback-id"
        });
        assert_eq!(
            extract_oidc_tenant(&nested, Some("org.tenant")).as_deref(),
            Some("east-clinic")
        );
        assert_eq!(
            extract_oidc_tenant(&nested, Some("https://idp.example.org/tenant_slug")).as_deref(),
            Some("west-clinic")
        );
        assert_eq!(
            extract_oidc_tenant(&nested, None).as_deref(),
            Some("fallback-id")
        );

        let slug_first = serde_json::json!({
            "tenant_slug": "primary-slug",
            "tenant_id": "secondary-id"
        });
        assert_eq!(
            extract_oidc_tenant(&slug_first, None).as_deref(),
            Some("primary-slug")
        );
        assert_eq!(
            extract_oidc_tenant(&slug_first, Some("missing")),
            None
        );
    }

    #[test]
    fn required_role_aligns_gateway_policy_and_mwl_endpoints() {
        assert_eq!(
            required_role_for_request(&Method::GET, "/api/gateway/peers/PACS_A/policy"),
            Role::Read
        );
        assert_eq!(
            required_role_for_request(&Method::PUT, "/api/gateway/peers/PACS_A/policy"),
            Role::Admin
        );
        assert_eq!(
            required_role_for_request(&Method::DELETE, "/api/gateway/peers/PACS_A/policy"),
            Role::Admin
        );
        assert_eq!(
            required_role_for_request(&Method::POST, "/api/gateway/mwl/query"),
            Role::Read
        );
        assert_eq!(
            required_role_for_request(&Method::POST, "/dicomweb/studies/1.2.3"),
            Role::Annotate
        );
        assert_eq!(
            required_role_for_request(&Method::GET, "/dicomweb/studies/1.2.3"),
            Role::Read
        );
        assert_eq!(
            required_role_for_request(&Method::GET, "/fhir/Patient"),
            Role::Read
        );
        assert_eq!(
            required_role_for_request(&Method::GET, "/fhir/Patient/PAT-001"),
            Role::Read
        );
        assert_eq!(
            required_role_for_request(&Method::GET, "/fhir/Patient/PAT-001/$everything"),
            Role::Read
        );
        assert_eq!(
            required_role_for_request(&Method::POST, "/fhir/Patient"),
            Role::Admin
        );
    }
}
