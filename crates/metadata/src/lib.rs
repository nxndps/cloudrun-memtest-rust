//! Google metadata server: instance identity and the metadata tree.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

fn metadata_get(path: &str) -> String {
    match metadata_fetch(path) {
        Ok(body) if body.is_empty() => "(empty)".to_string(),
        Ok(body) => body,
        Err(err) => format!("(failed: {err})"),
    }
}

struct MetadataResponse {
    status: String,
    location: String,
    body: String,
}

fn metadata_fetch(path: &str) -> Result<String, String> {
    let response = metadata_exchange(path)?;
    if !response.status.contains(" 200 ") {
        if response.body.is_empty() {
            return Err(response.status);
        }
        return Err(format!("{}; {}", response.status, response.body));
    }
    Ok(response.body)
}

fn metadata_exchange(path: &str) -> Result<MetadataResponse, String> {
    let addr: SocketAddr = "169.254.169.254:80".parse().expect("metadata addr");
    let timeout = Duration::from_millis(800);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let req = format!(
        "GET {path} HTTP/1.0\r\n\
         Host: metadata.google.internal\r\n\
         Metadata-Flavor: Google\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .ok_or_else(|| "metadata response had no body".to_string())?;
    let status = head.lines().next().unwrap_or("").trim().to_string();
    Ok(MetadataResponse {
        location: metadata_location_path(head),
        status,
        body: body.trim().to_string(),
    })
}

fn metadata_location_path(head: &str) -> String {
    let location = head
        .lines()
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("location").then(|| value.trim())
        })
        .unwrap_or("");
    if location.is_empty() {
        return String::new();
    }
    if let Some(scheme) = location.find("://") {
        if let Some(slash) = location[scheme + 3..].find('/') {
            return location[scheme + 3 + slash..].to_string();
        }
    }
    if location.starts_with('/') {
        location.to_string()
    } else {
        String::new()
    }
}

fn metadata_skip_reason(path: &str) -> Option<&'static str> {
    match path.trim_end_matches('/').rsplit('/').next() {
        Some("token" | "identity") => Some("credential"),
        Some("certificates" | "sh-host-certificate") => Some("certificate"),
        _ => None,
    }
}

fn metadata_child(parent: &str, entry: &str) -> String {
    let entry = entry.trim();
    if entry.starts_with('/') {
        entry.to_string()
    } else {
        format!("{parent}{entry}")
    }
}

enum MetadataKind {
    Value(String),
    Empty,
    Skipped(&'static str),
    Failed(String),
    Stopped,
}

struct MetadataEntry {
    path: String,
    kind: MetadataKind,
}

fn truncate_metadata_body(body: &str) -> String {
    if body.len() <= 8192 {
        return body.to_string();
    }
    let mut end = 8192;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let mut body = body[..end].to_string();
    body.push_str("...");
    body
}

fn metadata_walk(
    out: &mut Vec<MetadataEntry>,
    path: &str,
    depth: usize,
    seen: &mut HashSet<String>,
    count: &mut usize,
) {
    if depth > 16 || *count >= 400 {
        out.push(MetadataEntry {
            path: path.to_string(),
            kind: MetadataKind::Stopped,
        });
        return;
    }
    if !seen.insert(path.to_string()) {
        return;
    }
    *count += 1;
    if let Some(reason) = metadata_skip_reason(path) {
        out.push(MetadataEntry {
            path: path.to_string(),
            kind: MetadataKind::Skipped(reason),
        });
        return;
    }
    let response = match metadata_exchange(path) {
        Ok(response) => response,
        Err(err) => {
            out.push(MetadataEntry {
                path: path.to_string(),
                kind: MetadataKind::Failed(err),
            });
            return;
        }
    };
    if response.status.contains(" 301 ") || response.status.contains(" 302 ") {
        if response.location.ends_with('/') {
            metadata_walk(out, &response.location, depth, seen, count);
            return;
        }
    }
    if !response.status.contains(" 200 ") {
        let err = if response.body.is_empty() {
            response.status
        } else {
            format!("{}; {}", response.status, response.body)
        };
        out.push(MetadataEntry {
            path: path.to_string(),
            kind: MetadataKind::Failed(err),
        });
        return;
    }
    if !path.ends_with('/') {
        let kind = if response.body.is_empty() {
            MetadataKind::Empty
        } else {
            MetadataKind::Value(truncate_metadata_body(&response.body))
        };
        out.push(MetadataEntry {
            path: path.to_string(),
            kind,
        });
        return;
    }
    let entries: Vec<&str> = response
        .body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if entries.is_empty() {
        out.push(MetadataEntry {
            path: path.to_string(),
            kind: MetadataKind::Empty,
        });
        return;
    }
    for entry in entries {
        let child = metadata_child(path, entry);
        metadata_walk(out, &child, depth + 1, seen, count);
    }
}

fn metadata_format_entry(entry: &MetadataEntry) -> String {
    match &entry.kind {
        MetadataKind::Stopped => format!("{}: (stopped: walk limit)\n", entry.path),
        MetadataKind::Skipped(reason) => format!("{}: (skipped: {reason})\n", entry.path),
        MetadataKind::Failed(err) => format!("{}: (failed: {err})\n", entry.path),
        MetadataKind::Empty => format!("{}: (empty)\n", entry.path),
        MetadataKind::Value(body) if body.contains('\n') => {
            let mut text = format!("{}:\n", entry.path);
            for line in body.lines() {
                text.push_str("  ");
                text.push_str(line);
                text.push('\n');
            }
            text
        }
        MetadataKind::Value(body) => format!("{}: {body}\n", entry.path),
    }
}

fn metadata_entries() -> Vec<MetadataEntry> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut count = 0;
    metadata_walk(&mut out, "/computeMetadata/v1/", 0, &mut seen, &mut count);
    out
}

fn metadata_service_report() -> String {
    let mut out = String::from("=== metadata service ===\n");
    for entry in metadata_entries() {
        out.push_str(&metadata_format_entry(&entry));
    }
    out
}

fn metadata_display(raw: &str) -> String {
    if raw.starts_with("(failed:") || raw == "(empty)" || !raw.contains('/') {
        return raw.to_string();
    }
    match raw.rsplit('/').next() {
        Some(leaf) if !leaf.is_empty() => format!("{leaf} ({raw})"),
        _ => raw.to_string(),
    }
}

fn metadata_report() -> String {
    let id = metadata_get("/computeMetadata/v1/instance/id");
    let region = metadata_get("/computeMetadata/v1/instance/region");
    let zone = metadata_get("/computeMetadata/v1/instance/zone");
    let ip = metadata_get("/computeMetadata/v1/instance/network-interfaces/0/ip");
    format!(
        "=== metadata server ===\n\
         instance_id: {id}\n\
         region: {region_shown}\n\
         zone: {zone_shown}\n\
         ip: {ip}\n",
        region_shown = metadata_display(&region),
        zone_shown = metadata_display(&zone),
    )
}

fn probe_field(raw: String) -> ProbeField {
    if let Some(err) = raw.strip_prefix("(failed:") {
        let err = err.trim();
        let err = err.strip_suffix(')').unwrap_or(err).trim();
        return ProbeField {
            value: None,
            path: None,
            error: Some(err.to_string()),
        };
    }
    if raw == "(empty)" || raw.is_empty() {
        return ProbeField {
            value: None,
            path: None,
            error: Some("empty".to_string()),
        };
    }
    if raw.contains('/') {
        if let Some(leaf) = raw.rsplit('/').next() {
            if !leaf.is_empty() {
                return ProbeField {
                    value: Some(leaf.to_string()),
                    path: Some(raw),
                    error: None,
                };
            }
        }
    }
    ProbeField {
        value: Some(raw),
        path: None,
        error: None,
    }
}

fn metadata_json(entry: &MetadataEntry) -> MetadataItemJson {
    let mut item = MetadataItemJson {
        path: entry.path.clone(),
        value: None,
        skipped: None,
        error: None,
        empty: false,
        stopped: false,
    };
    match &entry.kind {
        MetadataKind::Value(body) => item.value = Some(body.clone()),
        MetadataKind::Empty => item.empty = true,
        MetadataKind::Skipped(reason) => item.skipped = Some((*reason).to_string()),
        MetadataKind::Failed(err) => item.error = Some(err.clone()),
        MetadataKind::Stopped => item.stopped = true,
    }
    item
}

#[derive(serde::Serialize)]
struct ProbeField {
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(serde::Serialize)]
pub struct MetadataItemJson {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "is_false")]
    empty: bool,
    #[serde(skip_serializing_if = "is_false")]
    stopped: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(serde::Serialize)]
pub struct Instance {
    id: ProbeField,
    region: ProbeField,
    zone: ProbeField,
    ip: ProbeField,
}

pub fn instance_text() -> String {
    metadata_report()
}

pub fn service_text() -> String {
    metadata_service_report()
}

pub fn instance() -> Instance {
    Instance {
        id: probe_field(metadata_get("/computeMetadata/v1/instance/id")),
        region: probe_field(metadata_get("/computeMetadata/v1/instance/region")),
        zone: probe_field(metadata_get("/computeMetadata/v1/instance/zone")),
        ip: probe_field(metadata_get(
            "/computeMetadata/v1/instance/network-interfaces/0/ip",
        )),
    }
}

pub fn items() -> Vec<MetadataItemJson> {
    metadata_entries().iter().map(metadata_json).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn metadata_walk_joins_children_and_skips_credentials() {
        assert_eq!(
            super::metadata_child("/computeMetadata/v1/instance/", "service-accounts/"),
            "/computeMetadata/v1/instance/service-accounts/"
        );
        assert_eq!(
            super::metadata_skip_reason(
                "/computeMetadata/v1/instance/service-accounts/default/token"
            ),
            Some("credential")
        );
        assert_eq!(
            super::metadata_skip_reason(
                "/computeMetadata/v1/instance/service-accounts/default/identity"
            ),
            Some("credential")
        );
        assert_eq!(
            super::metadata_skip_reason(
                "/computeMetadata/v1/instance/service-accounts/default/email"
            ),
            None
        );
        assert_eq!(
            super::metadata_skip_reason("/computeMetadata/v1/instance/attributes/certificates/"),
            Some("certificate")
        );
        assert_eq!(
            super::metadata_skip_reason(
                "/computeMetadata/v1/instance/attributes/sh-host-certificate"
            ),
            Some("certificate")
        );
        assert_eq!(
        super::metadata_location_path(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: http://metadata.google.internal/computeMetadata/v1/instance/\r\n"
        ),
        "/computeMetadata/v1/instance/"
    );
    }

    #[test]
    fn metadata_text_matches_structured_entries() {
        let value = super::MetadataEntry {
            path: "/computeMetadata/v1/instance/id".to_string(),
            kind: super::MetadataKind::Value("abc".to_string()),
        };
        assert_eq!(
            super::metadata_format_entry(&value),
            "/computeMetadata/v1/instance/id: abc\n"
        );
        let skipped = super::MetadataEntry {
            path: "/computeMetadata/v1/instance/service-accounts/default/token".to_string(),
            kind: super::MetadataKind::Skipped("credential"),
        };
        assert_eq!(
            super::metadata_format_entry(&skipped),
            "/computeMetadata/v1/instance/service-accounts/default/token: (skipped: credential)\n"
        );
        let multiline = super::MetadataEntry {
            path: "/computeMetadata/v1/instance/attributes".to_string(),
            kind: super::MetadataKind::Value("one\ntwo".to_string()),
        };
        assert_eq!(
            super::metadata_format_entry(&multiline),
            "/computeMetadata/v1/instance/attributes:\n  one\n  two\n"
        );
    }

    #[test]
    fn probe_field_splits_a_path_and_a_failure() {
        let region = super::probe_field("projects/100000000001/regions/us-central1".to_string());
        assert_eq!(region.value.as_deref(), Some("us-central1"));
        assert!(region.path.unwrap().contains("regions"));
        let failed = super::probe_field("(failed: HTTP/1.0 404 Not Found)".to_string());
        assert_eq!(failed.error.as_deref(), Some("HTTP/1.0 404 Not Found"));
        assert!(failed.value.is_none());
    }
}
