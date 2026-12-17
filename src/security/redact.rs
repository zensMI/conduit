use serde_json::Value;

const REDACTED: &str = "[REDACTED]";

/// Replaces known secret/credential patterns in `input` with `[REDACTED]`.
///
/// Redacts OpenAI/Anthropic keys (`sk-...`), GitHub tokens (`ghp_...`, `gho_...`, etc.),
/// Google API keys (`AIza...`), AWS access keys (`AKIA...`), JWTs (`eyJ...eyJ...`),
/// and HTTP `Bearer <token>` credentials.
pub fn redact_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &input[i..];
        let at_boundary = i == 0 || !is_ident_char(bytes[i - 1]);

        if at_boundary {
            if let Some(len) = match_bearer_token(rest) {
                out.push_str("Bearer ");
                out.push_str(REDACTED);
                i += len;
                continue;
            }
            if let Some(len) = match_jwt(rest) {
                out.push_str(REDACTED);
                i += len;
                continue;
            }
            if let Some(len) = match_sk_key(rest) {
                out.push_str(REDACTED);
                i += len;
                continue;
            }
            if let Some(len) = match_github_token(rest) {
                out.push_str(REDACTED);
                i += len;
                continue;
            }
            if let Some(len) = match_google_api_key(rest) {
                out.push_str(REDACTED);
                i += len;
                continue;
            }
            if let Some(len) = match_aws_access_key(rest) {
                out.push_str(REDACTED);
                i += len;
                continue;
            }
        }

        let ch = rest.chars().next().expect("non-empty slice");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Recursively redacts secrets in all string values within a JSON value.
pub fn redact_json(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_secrets(s)),
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_json(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_base64url_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn scan_while(bytes: &[u8], start: usize, pred: impl Fn(u8) -> bool) -> usize {
    let mut idx = start;
    while idx < bytes.len() && pred(bytes[idx]) {
        idx += 1;
    }
    idx
}

fn match_sk_key(rest: &str) -> Option<usize> {
    if !rest.starts_with("sk-") {
        return None;
    }
    let bytes = rest.as_bytes();
    let end = scan_while(bytes, 3, is_token_char);
    let suffix_len = end - 3;
    if suffix_len >= 12 && bytes[3..end].iter().any(|b| b.is_ascii_alphanumeric()) {
        Some(end)
    } else {
        None
    }
}

fn match_github_token(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        if rest.starts_with(prefix) {
            let end = scan_while(bytes, prefix.len(), |b| {
                b.is_ascii_alphanumeric() || b == b'_'
            });
            if end - prefix.len() >= 10 {
                return Some(end);
            }
        }
    }
    if rest.starts_with("github_pat_") {
        let prefix_len = "github_pat_".len();
        let end = scan_while(bytes, prefix_len, |b| {
            b.is_ascii_alphanumeric() || b == b'_'
        });
        if end - prefix_len >= 16 {
            return Some(end);
        }
    }
    None
}

fn match_google_api_key(rest: &str) -> Option<usize> {
    if !rest.starts_with("AIza") {
        return None;
    }
    let bytes = rest.as_bytes();
    let end = scan_while(bytes, 4, is_token_char);
    if end - 4 >= 16 {
        Some(end)
    } else {
        None
    }
}

fn match_aws_access_key(rest: &str) -> Option<usize> {
    if !rest.starts_with("AKIA") {
        return None;
    }
    let bytes = rest.as_bytes();
    let end = scan_while(bytes, 4, |b| b.is_ascii_uppercase() || b.is_ascii_digit());
    if end - 4 >= 12 {
        Some(end)
    } else {
        None
    }
}

fn match_jwt(rest: &str) -> Option<usize> {
    if !rest.starts_with("eyJ") {
        return None;
    }
    let bytes = rest.as_bytes();
    let header_end = scan_while(bytes, 3, is_base64url_char);
    if header_end == 3 || bytes.get(header_end) != Some(&b'.') {
        return None;
    }
    let payload_start = header_end + 1;
    if !rest[payload_start..].starts_with("eyJ") {
        return None;
    }
    let payload_end = scan_while(bytes, payload_start + 3, is_base64url_char);
    if payload_end == payload_start + 3 {
        return None;
    }
    if bytes.get(payload_end) == Some(&b'.') {
        let sig_end = scan_while(bytes, payload_end + 1, is_base64url_char);
        Some(sig_end)
    } else {
        Some(payload_end)
    }
}

fn match_bearer_token(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    if bytes.len() < 8 || !rest[..6].eq_ignore_ascii_case("bearer") {
        return None;
    }
    if !matches!(bytes[6], b' ' | b'\t') {
        return None;
    }
    let mut tok_start = 6;
    while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
        tok_start += 1;
    }
    let mut tok_end = scan_while(bytes, tok_start, |b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
    });
    while tok_end > tok_start && bytes[tok_end - 1] == b'.' {
        tok_end -= 1;
    }
    if tok_end - tok_start >= 6 {
        Some(tok_end)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_all_supported_secret_types_and_preserves_normal_text() {
        let input = concat!(
            "openai=sk-proj-abcdef1234567890 ",
            "anthropic=sk-ant-api03-xyz987654321 ",
            "ghp=ghp_1234567890abcdef ",
            "gho=gho_abcdef1234567890 ",
            "google=AIzaSyD-1234567890abcdefg ",
            "aws=AKIAIOSFODNN7EXAMPLE ",
            "auth=\"Authorization: Bearer super_secret_token_123\" ",
            "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature_part_xyz ",
            "safe=sk-short disk-cache hello-world"
        );

        let redacted = redact_secrets(input);
        assert!(redacted.contains("openai=[REDACTED]"));
        assert!(redacted.contains("anthropic=[REDACTED]"));
        assert!(redacted.contains("ghp=[REDACTED]"));
        assert!(redacted.contains("gho=[REDACTED]"));
        assert!(redacted.contains("google=[REDACTED]"));
        assert!(redacted.contains("aws=[REDACTED]"));
        assert!(redacted.contains("Authorization: Bearer [REDACTED]"));
        assert!(redacted.contains("jwt=[REDACTED]"));
        assert!(redacted.contains("safe=sk-short disk-cache hello-world"));
    }

    #[test]
    fn redact_json_walks_nested_objects_and_arrays() {
        let payload = json!({
            "token": "ghp_1234567890abcdef",
            "nested": {
                "headers": ["Bearer my_secret_bearer_token", "plain"],
                "count": 42,
                "ok": true
            }
        });

        let redacted = redact_json(&payload);
        assert_eq!(redacted["token"], "[REDACTED]");
        assert_eq!(redacted["nested"]["headers"][0], "Bearer [REDACTED]");
        assert_eq!(redacted["nested"]["headers"][1], "plain");
        assert_eq!(redacted["nested"]["count"], 42);
        assert_eq!(redacted["nested"]["ok"], true);
    }

    #[test]
    fn redact_secrets_handles_multibyte_utf8_cleanly() {
        let text = "Chave: sk-1234567890abcdef — ok ✓";
        assert_eq!(redact_secrets(text), "Chave: [REDACTED] — ok ✓");
    }
}
