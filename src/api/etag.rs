use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH, VARY};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use sha2::{Digest, Sha256};

use super::ApiError;

/// Builds a quoted strong HTTP `ETag` (`"<32-hex>"`) from length-prefixed parts
/// using SHA-256 so boundary ambiguity (e.g. `["ab","c"]` vs `["a","bc"]`) cannot collide.
pub(super) fn build_strong_etag(parts: &[&str]) -> (String, HeaderValue) {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    let quoted = format!("\"{hex}\"");
    let header_value =
        HeaderValue::from_str(&quoted).expect("hex-quoted ETag is always a valid HTTP header");
    (quoted, header_value)
}

/// Evaluates `If-None-Match` against `current_etag` using RFC 9110 §13.1.2 weak comparison.
pub(super) fn matches_if_none_match(headers: &HeaderMap, current_etag: &str) -> bool {
    let current_opaque = current_etag.strip_prefix("W/").unwrap_or(current_etag);
    for raw_val in headers.get_all(IF_NONE_MATCH) {
        let Ok(header_str) = raw_val.to_str() else {
            continue;
        };
        for token in header_str.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "*" {
                return true;
            }
            let candidate_opaque = trimmed.strip_prefix("W/").unwrap_or(trimmed);
            if candidate_opaque == current_opaque {
                return true;
            }
        }
    }
    false
}

/// Builds an empty `304 Not Modified` response preserving cache validators.
pub(super) fn not_modified_response(
    etag: HeaderValue,
    cache_control: &'static str,
    vary: Option<&'static str>,
) -> Result<Response, ApiError> {
    let mut builder = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(ETAG, etag)
        .header(CACHE_CONTROL, cache_control);
    if let Some(v) = vary {
        builder = builder.header(VARY, v);
    }
    builder
        .body(Body::empty())
        .map_err(|e| ApiError::BadRequest(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strong_etag_is_quoted_hex_and_length_prefixed() {
        let (a, hdr_a) = build_strong_etag(&["ab", "c"]);
        let (b, _) = build_strong_etag(&["a", "bc"]);
        assert_ne!(a, b);
        assert!(a.starts_with('"') && a.ends_with('"'));
        assert_eq!(a.len(), 34);
        assert_eq!(hdr_a.to_str().unwrap(), a);
    }

    #[test]
    fn if_none_match_handles_exact_weak_list_wildcard_and_mismatch() {
        let (etag, _) = build_strong_etag(&["1", "wado-meta", "series", "1.2.3"]);
        let mut h = HeaderMap::new();
        assert!(!matches_if_none_match(&h, &etag));

        // Exact match
        h.insert(IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
        assert!(matches_if_none_match(&h, &etag));

        // Weak match per RFC 9110 §13.1.2
        h.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&format!("W/{etag}")).unwrap(),
        );
        assert!(matches_if_none_match(&h, &etag));

        // Comma-separated list match
        h.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"deadbeef\", {etag}, \"other\"")).unwrap(),
        );
        assert!(matches_if_none_match(&h, &etag));

        // Wildcard match
        h.insert(IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(matches_if_none_match(&h, &etag));

        // Mismatch
        h.insert(IF_NONE_MATCH, HeaderValue::from_static("\"00000000\""));
        assert!(!matches_if_none_match(&h, &etag));
    }
}
