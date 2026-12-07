//! Auth and identity headers on an incoming request.
//!
//! Token values are redacted. Identity headers are shown. A JWT payload contributes
//! only iss, sub, aud, email, hd, azp, exp, iat, and email_verified.

use serde::Serialize;
use serde_json::Value;

/// Watched headers, plus any other JWT, authorization, or token header, and auth cookies.
#[derive(Debug, Serialize)]
pub struct AuthJson {
    pub headers: Vec<Finding>,
    pub cookies: Vec<Finding>,
    pub other_cookies: u64,
}

/// One header or cookie. Absent watched headers are included so a missing value is visible.
#[derive(Debug, Serialize)]
pub struct Finding {
    pub name: String,
    pub source: &'static str,
    pub kind: &'static str,
    pub present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    pub jwt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redacted: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claims: Option<Claims>,
}

/// Allowlisted identity claims. Other payload fields are dropped.
#[derive(Debug, Serialize)]
pub struct Claims {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aud: Option<Aud>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub azp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exp: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iat: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email_verified: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

/// JWT `aud` is either one string or an array of strings.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Aud {
    One(String),
    Many(Vec<String>),
}

#[derive(Clone, Copy)]
enum Mode {
    Token,
    Identity,
    Userinfo,
}

struct Watched {
    name: &'static str,
    kind: &'static str,
    mode: Mode,
}

const WATCHED: &[Watched] = &[
    Watched {
        name: "authorization",
        kind: "iam",
        mode: Mode::Token,
    },
    Watched {
        name: "proxy-authorization",
        kind: "iam",
        mode: Mode::Token,
    },
    Watched {
        name: "x-forwarded-authorization",
        kind: "iam",
        mode: Mode::Token,
    },
    Watched {
        name: "x-serverless-authorization",
        kind: "iam",
        mode: Mode::Token,
    },
    Watched {
        name: "x-goog-iap-jwt-assertion",
        kind: "iap",
        mode: Mode::Token,
    },
    Watched {
        name: "x-goog-iam-authorization-token",
        kind: "iam",
        mode: Mode::Token,
    },
    Watched {
        name: "x-goog-authenticated-user-email",
        kind: "identity",
        mode: Mode::Identity,
    },
    Watched {
        name: "x-goog-authenticated-user-id",
        kind: "identity",
        mode: Mode::Identity,
    },
    Watched {
        name: "x-goog-iam-authority-selector",
        kind: "identity",
        mode: Mode::Identity,
    },
    Watched {
        name: "x-endpoint-api-userinfo",
        kind: "userinfo",
        mode: Mode::Userinfo,
    },
    Watched {
        name: "x-apigateway-api-userinfo",
        kind: "userinfo",
        mode: Mode::Userinfo,
    },
];

/// Identity values longer than this are redacted instead of shown.
const IDENTITY_MAX_CHARS: usize = 256;
/// A claim longer than this is dropped so a token stuffed into an allowlisted field is not shown.
const CLAIM_MAX_CHARS: usize = 512;

pub fn inspect<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> AuthJson {
    let pairs: Vec<(String, String)> = headers
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
        .collect();
    let mut used = vec![false; pairs.len()];
    let mut header_findings = Vec::new();

    for watched in WATCHED {
        let mut found = false;
        for (index, (name, value)) in pairs.iter().enumerate() {
            if name == watched.name {
                used[index] = true;
                found = true;
                header_findings.push(finding_from_value(
                    watched.name,
                    "header",
                    watched.kind,
                    watched.mode,
                    value,
                ));
            }
        }
        if !found {
            header_findings.push(absent(watched.name, "header", watched.kind));
        }
    }

    for (index, (name, value)) in pairs.iter().enumerate() {
        if used[index] || name == "cookie" {
            continue;
        }
        if let Some(kind) = extra_kind(name, value) {
            header_findings.push(finding_from_value(name, "header", kind, Mode::Token, value));
        }
    }

    let mut cookies = Vec::new();
    let mut other_cookies = 0u64;
    for (name, value) in &pairs {
        if name != "cookie" {
            continue;
        }
        for piece in value.split(';') {
            let piece = piece.trim();
            if piece.is_empty() {
                continue;
            }
            let (cookie_name, cookie_value) = match piece.split_once('=') {
                Some((cookie_name, cookie_value)) => (cookie_name.trim(), cookie_value.trim()),
                None => (piece, ""),
            };
            if cookie_name.is_empty() {
                continue;
            }
            if cookie_interesting(cookie_name) || jwt_parts(cookie_value).is_some() {
                let kind = cookie_kind(cookie_name, jwt_parts(cookie_value).is_some());
                cookies.push(finding_from_value(
                    cookie_name,
                    "cookie",
                    kind,
                    Mode::Token,
                    cookie_value,
                ));
            } else {
                other_cookies += 1;
            }
        }
    }

    AuthJson {
        headers: header_findings,
        cookies,
        other_cookies,
    }
}

pub fn text<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    format_text(&inspect(headers))
}

pub fn json<'a>(headers: impl IntoIterator<Item = (&'a str, &'a str)>) -> AuthJson {
    inspect(headers)
}

fn absent(name: &str, source: &'static str, kind: &'static str) -> Finding {
    Finding {
        name: name.to_string(),
        source,
        kind,
        present: false,
        scheme: None,
        jwt: false,
        length: None,
        redacted: None,
        identity: None,
        claims: None,
    }
}

fn finding_from_value(
    name: &str,
    source: &'static str,
    kind: &'static str,
    mode: Mode,
    raw: &str,
) -> Finding {
    let raw = raw.trim();
    match mode {
        Mode::Token => token_finding(name, source, kind, raw),
        Mode::Identity => identity_finding(name, source, kind, raw),
        Mode::Userinfo => userinfo_finding(name, source, kind, raw),
    }
}

fn token_finding(name: &str, source: &'static str, kind: &'static str, raw: &str) -> Finding {
    let (scheme, credential) = split_scheme(raw);
    let parts = jwt_parts(credential);
    let claims = parts.and_then(|(_, payload, _)| claims_from_jwt_payload(payload));
    Finding {
        name: name.to_string(),
        source,
        kind,
        present: true,
        scheme: scheme.map(str::to_string),
        jwt: parts.is_some(),
        length: Some(credential.chars().count()),
        redacted: Some(redact(credential)),
        identity: None,
        claims,
    }
}

fn identity_finding(name: &str, source: &'static str, kind: &'static str, raw: &str) -> Finding {
    if let Some((_, payload, _)) = jwt_parts(raw) {
        return Finding {
            name: name.to_string(),
            source,
            kind,
            present: true,
            scheme: None,
            jwt: true,
            length: Some(raw.chars().count()),
            redacted: Some(redact(raw)),
            identity: None,
            claims: claims_from_jwt_payload(payload),
        };
    }
    let length = raw.chars().count();
    if length > IDENTITY_MAX_CHARS || raw.chars().any(|c| c.is_control()) {
        return Finding {
            name: name.to_string(),
            source,
            kind,
            present: true,
            scheme: None,
            jwt: false,
            length: Some(length),
            redacted: Some(redact(raw)),
            identity: None,
            claims: None,
        };
    }
    Finding {
        name: name.to_string(),
        source,
        kind,
        present: true,
        scheme: None,
        jwt: false,
        length: Some(length),
        redacted: None,
        identity: Some(raw.to_string()),
        claims: None,
    }
}

fn userinfo_finding(name: &str, source: &'static str, kind: &'static str, raw: &str) -> Finding {
    let parts = jwt_parts(raw);
    let claims = if let Some((_, payload, _)) = parts {
        claims_from_jwt_payload(payload)
    } else {
        claims_from_userinfo(raw)
    };
    Finding {
        name: name.to_string(),
        source,
        kind,
        present: true,
        scheme: None,
        jwt: parts.is_some(),
        length: Some(raw.chars().count()),
        redacted: Some(redact(raw)),
        identity: None,
        claims,
    }
}

fn extra_kind(name: &str, value: &str) -> Option<&'static str> {
    let jwt =
        jwt_parts(value.trim()).is_some() || jwt_parts(split_scheme(value.trim()).1).is_some();
    let named = name.contains("jwt") || name.contains("authorization") || name.contains("token");
    if !named && !jwt {
        return None;
    }
    if name.contains("iap") {
        Some("iap")
    } else if jwt || name.contains("jwt") {
        Some("jwt")
    } else if name.contains("authorization") {
        Some("iam")
    } else {
        Some("token")
    }
}

fn cookie_interesting(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("iap") || name.contains("jwt") || name.contains("token") || name.contains("auth")
}

fn cookie_kind(name: &str, jwt: bool) -> &'static str {
    let name = name.to_ascii_lowercase();
    if name.contains("iap") {
        "iap"
    } else if jwt || name.contains("jwt") {
        "jwt"
    } else {
        "token"
    }
}

fn split_scheme(value: &str) -> (Option<&str>, &str) {
    let value = value.trim();
    if let Some((scheme, rest)) = value.split_once(char::is_whitespace) {
        if is_scheme(scheme) {
            return (Some(scheme), rest.trim());
        }
    }
    (None, value)
}

fn is_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Values of 12 characters or fewer are replaced entirely. Longer values keep 4 characters
/// on each end so the report can be matched to a log without carrying the secret.
fn redact(value: &str) -> String {
    let length = value.chars().count();
    if length <= 12 {
        return format!("<redacted len={length}>");
    }
    let prefix: String = value.chars().filter(|c| !c.is_control()).take(4).collect();
    let suffix: String = value
        .chars()
        .rev()
        .filter(|c| !c.is_control())
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{prefix}...{suffix} len={length}")
}

fn jwt_parts(value: &str) -> Option<(&str, &str, &str)> {
    let mut parts = value.split('.');
    let header = parts.next()?;
    let payload = parts.next()?;
    let signature = parts.next()?;
    if parts.next().is_some() || payload.is_empty() || !header.starts_with("eyJ") {
        return None;
    }
    if !is_b64url_token(header) || !is_b64url_token(payload) {
        return None;
    }
    if !signature.is_empty() && !is_b64url_token(signature) {
        return None;
    }
    Some((header, payload, signature))
}

fn is_b64url_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| matches!(c, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'='))
}

fn claims_from_jwt_payload(payload_b64: &str) -> Option<Claims> {
    let value = decode_json(payload_b64)?;
    let obj = value.as_object()?;
    let claims = Claims {
        iss: json_string(obj.get("iss")),
        sub: json_string(obj.get("sub")),
        aud: json_aud(obj.get("aud")),
        email: json_string(obj.get("email")),
        hd: json_string(obj.get("hd")),
        azp: json_string(obj.get("azp")),
        exp: obj.get("exp").and_then(json_i64),
        iat: obj.get("iat").and_then(json_i64),
        email_verified: obj.get("email_verified").and_then(Value::as_bool),
        id: None,
        user_id: None,
    };
    if claims.is_empty() {
        None
    } else {
        Some(claims)
    }
}

fn claims_from_userinfo(raw: &str) -> Option<Claims> {
    let value = decode_json(raw)?;
    let obj = value.as_object()?;
    let claims = Claims {
        iss: json_string(obj.get("iss")).or_else(|| json_string(obj.get("issuer"))),
        sub: json_string(obj.get("sub")),
        aud: json_aud(obj.get("aud")),
        email: json_string(obj.get("email")),
        hd: json_string(obj.get("hd")),
        azp: None,
        exp: obj.get("exp").and_then(json_i64),
        iat: obj.get("iat").and_then(json_i64),
        email_verified: None,
        id: json_string(obj.get("id")),
        user_id: json_string(obj.get("user_id")),
    };
    if claims.is_empty() {
        None
    } else {
        Some(claims)
    }
}

fn decode_json(raw: &str) -> Option<Value> {
    let bytes = base64_decode(raw.trim())?;
    let text = String::from_utf8(bytes).ok()?;
    serde_json::from_str(&text).ok()
}

fn json_string(value: Option<&Value>) -> Option<String> {
    clean_claim(value?.as_str()?)
}

fn json_aud(value: Option<&Value>) -> Option<Aud> {
    match value? {
        Value::String(text) => clean_claim(text).map(Aud::One),
        Value::Array(items) => {
            let many: Vec<String> = items
                .iter()
                .filter_map(|item| item.as_str().and_then(clean_claim))
                .collect();
            if many.is_empty() {
                None
            } else {
                Some(Aud::Many(many))
            }
        }
        _ => None,
    }
}

fn clean_claim(text: &str) -> Option<String> {
    if text.chars().count() > CLAIM_MAX_CHARS || text.chars().any(|c| c.is_control()) {
        None
    } else {
        Some(text.to_string())
    }
}

fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|n| i64::try_from(n).ok()))
}

impl Claims {
    fn is_empty(&self) -> bool {
        self.iss.is_none()
            && self.sub.is_none()
            && self.aud.is_none()
            && self.email.is_none()
            && self.hd.is_none()
            && self.azp.is_none()
            && self.exp.is_none()
            && self.iat.is_none()
            && self.email_verified.is_none()
            && self.id.is_none()
            && self.user_id.is_none()
    }
}

fn format_text(report: &AuthJson) -> String {
    let mut out = String::from("=== auth ===\n");
    for finding in &report.headers {
        out.push_str(&format_finding(finding));
    }
    if report.cookies.is_empty() {
        out.push_str("cookies: none\n");
    } else {
        for finding in &report.cookies {
            out.push_str(&format_finding(finding));
        }
    }
    out.push_str(&format!("other_cookies: {}\n", report.other_cookies));
    out
}

fn format_finding(finding: &Finding) -> String {
    let mut line = format!("{} {}:", finding.source, finding.name);
    if !finding.present {
        line.push_str(&format!(" absent kind={}\n", finding.kind));
        return line;
    }
    line.push_str(&format!(
        " present kind={} jwt={}",
        finding.kind,
        if finding.jwt { "yes" } else { "no" }
    ));
    if let Some(scheme) = &finding.scheme {
        line.push_str(&format!(" scheme={scheme}"));
    }
    if let Some(length) = finding.length {
        line.push_str(&format!(" len={length}"));
    }
    if let Some(redacted) = &finding.redacted {
        line.push_str(&format!(" redacted={redacted}"));
    }
    if let Some(identity) = &finding.identity {
        line.push_str(&format!(" identity={identity}"));
    }
    line.push('\n');
    if let Some(claims) = &finding.claims {
        line.push_str(&format_claims(claims));
    }
    line
}

fn format_claims(claims: &Claims) -> String {
    let mut out = String::new();
    let mut push = |key: &str, value: &str| {
        out.push_str("  ");
        out.push_str(key);
        out.push_str(": ");
        out.push_str(value);
        out.push('\n');
    };
    if let Some(value) = &claims.iss {
        push("iss", value);
    }
    if let Some(value) = &claims.sub {
        push("sub", value);
    }
    if let Some(value) = &claims.aud {
        match value {
            Aud::One(one) => push("aud", one),
            Aud::Many(many) => push("aud", &many.join(", ")),
        }
    }
    if let Some(value) = &claims.email {
        push("email", value);
    }
    if let Some(value) = &claims.hd {
        push("hd", value);
    }
    if let Some(value) = &claims.azp {
        push("azp", value);
    }
    if let Some(value) = claims.exp {
        push("exp", &value.to_string());
    }
    if let Some(value) = claims.iat {
        push("iat", &value.to_string());
    }
    if let Some(value) = claims.email_verified {
        push("email_verified", if value { "true" } else { "false" });
    }
    if let Some(value) = &claims.id {
        push("id", value);
    }
    if let Some(value) = &claims.user_id {
        push("user_id", value);
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    let mut end = bytes.len();
    let mut padding = 0;
    while end > 0 && bytes[end - 1] == b'=' {
        padding += 1;
        end -= 1;
    }
    if padding > 2 {
        return None;
    }
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in &bytes[..end] {
        let value = base64_value(byte)?;
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if bits > 0 && acc != 0 {
        return None;
    }
    Some(out)
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(headers: &[(&str, &str)]) -> (String, String) {
        let text = text(headers.iter().copied());
        let json = serde_json::to_string(&json(headers.iter().copied())).unwrap();
        (text, json)
    }

    fn assert_absent(haystack: &str, needles: &[&str]) {
        for needle in needles {
            assert!(!haystack.contains(needle), "leaked {needle} in {haystack}");
        }
    }

    fn b64_encode(data: &[u8], url: bool, pad: bool) -> String {
        let table: &[u8] = if url {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"
        } else {
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        };
        let mut out = String::new();
        let mut index = 0;
        while index + 3 <= data.len() {
            let n = ((data[index] as u32) << 16)
                | ((data[index + 1] as u32) << 8)
                | data[index + 2] as u32;
            out.push(table[((n >> 18) & 63) as usize] as char);
            out.push(table[((n >> 12) & 63) as usize] as char);
            out.push(table[((n >> 6) & 63) as usize] as char);
            out.push(table[(n & 63) as usize] as char);
            index += 3;
        }
        let rest = &data[index..];
        if rest.len() == 1 {
            let n = (rest[0] as u32) << 16;
            out.push(table[((n >> 18) & 63) as usize] as char);
            out.push(table[((n >> 12) & 63) as usize] as char);
            if pad {
                out.push_str("==");
            }
        } else if rest.len() == 2 {
            let n = ((rest[0] as u32) << 16) | ((rest[1] as u32) << 8);
            out.push(table[((n >> 18) & 63) as usize] as char);
            out.push(table[((n >> 12) & 63) as usize] as char);
            out.push(table[((n >> 6) & 63) as usize] as char);
            if pad {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn decodes_base64url_and_padded_standard() {
        assert_eq!(base64_decode("aGk").unwrap(), b"hi");
        assert_eq!(base64_decode("YQ").unwrap(), b"a");
        assert_eq!(base64_decode("YQ==").unwrap(), b"a");
    }

    #[test]
    fn watched_headers_are_listed_when_absent() {
        let report = json(std::iter::empty::<(&str, &str)>());
        assert_eq!(report.headers.len(), WATCHED.len());
        assert_eq!(report.other_cookies, 0);
        assert!(report.cookies.is_empty());
        let authorization = report
            .headers
            .iter()
            .find(|finding| finding.name == "authorization")
            .unwrap();
        assert!(!authorization.present);
        assert_eq!(authorization.kind, "iam");
        assert!(authorization.redacted.is_none());
        let (text, json) = rendered(&[]);
        assert!(
            text.contains("header authorization: absent kind=iam"),
            "{text}"
        );
        assert!(text.contains("cookies: none"), "{text}");
        assert!(text.contains("other_cookies: 0"), "{text}");
        assert!(json.contains("\"present\":false"), "{json}");
    }

    #[test]
    fn bearer_jwt_is_redacted_and_claims_are_shown() {
        let payload = serde_json::json!({
            "iss": "https://accounts.google.com",
            "sub": "user-1",
            "aud": ["memprobe", "other"],
            "email": "user@example.com",
            "email_verified": true,
            "azp": "client-id",
            "hd": "example.com",
            "exp": 1700000000,
            "iat": 1690000000,
            "access_token": "ACCESS_TOKEN_SHOULD_NOT_APPEAR",
            "google": {"access_token": "NESTED_SECRET"}
        });
        let payload_json = serde_json::to_string(&payload).unwrap();
        let payload_b64 = b64_encode(payload_json.as_bytes(), true, false);
        let header_b64 = b64_encode(br#"{"alg":"none"}"#, true, false);
        let signature = "sigSECRETsigSECRETzzzz";
        let token = format!("{header_b64}.{payload_b64}.{signature}");
        let headers = [
            ("Authorization", format!("Bearer {token}")),
            ("X-Goog-IAP-JWT-Assertion", token.clone()),
            (
                "X-Custom-Token",
                "custom-TOKEN-header-secret-value".to_string(),
            ),
        ];
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let (text, body) = rendered(&pairs);
        let report = json(pairs.iter().copied());
        let authorization = report
            .headers
            .iter()
            .find(|finding| finding.name == "authorization")
            .unwrap();
        assert!(authorization.present);
        assert_eq!(authorization.scheme.as_deref(), Some("Bearer"));
        assert!(authorization.jwt);
        assert_eq!(authorization.kind, "iam");
        let claims = authorization.claims.as_ref().unwrap();
        assert_eq!(claims.email.as_deref(), Some("user@example.com"));
        assert_eq!(claims.iss.as_deref(), Some("https://accounts.google.com"));
        assert!(text.contains("user@example.com"), "{text}");
        assert!(text.contains("https://accounts.google.com"), "{text}");
        assert!(body.contains("\"email\":\"user@example.com\""), "{body}");
        let iap = report
            .headers
            .iter()
            .find(|finding| finding.name == "x-goog-iap-jwt-assertion")
            .unwrap();
        assert_eq!(iap.kind, "iap");
        assert!(iap.jwt);
        let extra = report
            .headers
            .iter()
            .find(|finding| finding.name == "x-custom-token")
            .unwrap();
        assert_eq!(extra.kind, "token");
        assert!(!extra.jwt);
        assert_absent(
            &text,
            &[
                &token,
                &payload_b64,
                signature,
                header_b64.as_str(),
                "ACCESS_TOKEN_SHOULD_NOT_APPEAR",
                "NESTED_SECRET",
                "custom-TOKEN-header-secret-value",
            ],
        );
        assert_absent(
            &body,
            &[
                &token,
                &payload_b64,
                signature,
                "ACCESS_TOKEN_SHOULD_NOT_APPEAR",
                "NESTED_SECRET",
                "access_token",
                "custom-TOKEN-header-secret-value",
            ],
        );
    }

    #[test]
    fn iap_email_is_shown() {
        let headers = [(
            "X-Goog-Authenticated-User-Email",
            "accounts.google.com:ada@example.com",
        )];
        let (text, body) = rendered(&headers);
        assert!(
            text.contains("identity=accounts.google.com:ada@example.com"),
            "{text}"
        );
        assert!(
            body.contains("accounts.google.com:ada@example.com"),
            "{body}"
        );
        let report = json(headers);
        let email = report
            .headers
            .iter()
            .find(|finding| finding.name == "x-goog-authenticated-user-email")
            .unwrap();
        assert_eq!(email.kind, "identity");
        assert_eq!(
            email.identity.as_deref(),
            Some("accounts.google.com:ada@example.com")
        );
        assert!(email.redacted.is_none());
    }

    #[test]
    fn basic_credential_is_not_decoded() {
        let password = "p4ss-UNIQUE-basic";
        let plain = format!("memprobe:{password}");
        let encoded = b64_encode(plain.as_bytes(), false, true);
        let headers = [("Authorization", format!("Basic {encoded}"))];
        let pairs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let (text, body) = rendered(&pairs);
        let report = json(pairs.iter().copied());
        let authorization = report
            .headers
            .iter()
            .find(|finding| finding.name == "authorization")
            .unwrap();
        assert_eq!(authorization.scheme.as_deref(), Some("Basic"));
        assert!(!authorization.jwt);
        assert!(authorization.claims.is_none());
        assert_absent(&text, &[password, &encoded, &plain]);
        assert_absent(&body, &[password, &encoded, &plain]);
    }

    #[test]
    fn iap_cookie_is_redacted_and_other_cookies_are_counted() {
        let cookie = "GCP_IAP_AUTH_TOKEN_0=iap-SECRET-cookie-value-xyz; theme=unrelated-theme-value; GCP_IAP_UID=uid-should-be-redacted";
        let headers = [("Cookie", cookie)];
        let (text, body) = rendered(&headers);
        let report = json(headers);
        assert_eq!(report.other_cookies, 1);
        assert_eq!(report.cookies.len(), 2);
        assert!(text.contains("cookie GCP_IAP_AUTH_TOKEN_0:"), "{text}");
        assert!(text.contains("other_cookies: 1"), "{text}");
        assert!(body.contains("\"other_cookies\":1"), "{body}");
        let auth_cookie = report
            .cookies
            .iter()
            .find(|finding| finding.name == "GCP_IAP_AUTH_TOKEN_0")
            .unwrap();
        assert_eq!(auth_cookie.kind, "iap");
        assert!(auth_cookie.redacted.is_some());
        assert_absent(
            &text,
            &[
                "iap-SECRET-cookie-value-xyz",
                "unrelated-theme-value",
                "uid-should-be-redacted",
            ],
        );
        assert_absent(
            &body,
            &[
                "iap-SECRET-cookie-value-xyz",
                "unrelated-theme-value",
                "uid-should-be-redacted",
                "theme",
            ],
        );
    }

    #[test]
    fn short_secret_is_not_echoed() {
        let headers = [("Authorization", "Bearer zq7k")];
        let (text, body) = rendered(&headers);
        assert!(text.contains("<redacted len=4>"), "{text}");
        assert!(body.contains("<redacted len=4>"), "{body}");
        assert_absent(&text, &["zq7k"]);
        assert_absent(&body, &["zq7k"]);
    }

    #[test]
    fn userinfo_email_is_shown_and_raw_value_is_redacted() {
        let payload = serde_json::json!({
            "email": "ada@example.com",
            "id": "99",
            "issuer": "https://accounts.google.com",
            "user_id": "99",
            "hd": "example.com",
            "access_token": "USERINFO_SECRET_VALUE"
        });
        let raw = b64_encode(
            serde_json::to_string(&payload).unwrap().as_bytes(),
            true,
            true,
        );
        let headers = [("X-Endpoint-API-UserInfo", raw.as_str())];
        let (text, body) = rendered(&headers);
        let report = json(headers);
        let userinfo = report
            .headers
            .iter()
            .find(|finding| finding.name == "x-endpoint-api-userinfo")
            .unwrap();
        assert_eq!(userinfo.kind, "userinfo");
        assert!(!userinfo.jwt);
        assert!(userinfo.redacted.is_some());
        let claims = userinfo.claims.as_ref().unwrap();
        assert_eq!(claims.email.as_deref(), Some("ada@example.com"));
        assert_eq!(claims.id.as_deref(), Some("99"));
        assert_eq!(claims.iss.as_deref(), Some("https://accounts.google.com"));
        assert!(text.contains("email: ada@example.com"), "{text}");
        assert_absent(&text, &[&raw, "USERINFO_SECRET_VALUE"]);
        assert_absent(&body, &[&raw, "USERINFO_SECRET_VALUE", "access_token"]);
    }
}
