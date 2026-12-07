//! External address from ipinfo.io, cached for one hour.

use std::io::{self, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Same request as `curl https://ipinfo.io/json`. The scratch image has no
/// curl binary, so the process performs the GET itself.
const IPINFO_URL: &str = "https://ipinfo.io/json";
const IPINFO_REFRESH: Duration = Duration::from_secs(60 * 60);
const IPINFO_TIMEOUT: Duration = Duration::from_secs(5);
const IPINFO_MAX_BYTES: usize = 64 * 1024;

struct IpinfoCache {
    fetched_at: Option<Instant>,
    body: String,
}

static IPINFO: Mutex<IpinfoCache> = Mutex::new(IpinfoCache {
    fetched_at: None,
    body: String::new(),
});

fn ipinfo_lock() -> std::sync::MutexGuard<'static, IpinfoCache> {
    IPINFO.lock().unwrap_or_else(|err| err.into_inner())
}

/// Empty age means the probe has never run. A stored age refreshes only at
/// the one-hour mark, including after a failed fetch.
fn ipinfo_refresh_due(age: Option<Duration>, refresh: Duration) -> bool {
    match age {
        None => true,
        Some(age) => age >= refresh,
    }
}

fn fetch_ipinfo() -> String {
    let agent = ureq::AgentBuilder::new().timeout(IPINFO_TIMEOUT).build();
    let response = match agent
        .get(IPINFO_URL)
        .set("Accept", "application/json")
        .set("User-Agent", "memprobe")
        .call()
    {
        Ok(response) => response,
        Err(err) => return format!("(failed: {err})"),
    };
    match response.into_string() {
        Ok(body) => pretty_ipinfo(&body),
        Err(err) => format!("(failed: {err})"),
    }
}

fn pretty_ipinfo(body: &str) -> String {
    let body = if body.len() > IPINFO_MAX_BYTES {
        let mut end = IPINFO_MAX_BYTES;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        &body[..end]
    } else {
        body
    };
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| body.to_string()),
        Err(_) => body.trim().to_string(),
    }
}

fn ipinfo_should_fetch(force: bool, age: Option<Duration>) -> bool {
    force || ipinfo_refresh_due(age, IPINFO_REFRESH)
}

fn refresh_ipinfo(force: bool) {
    {
        let mut cache = ipinfo_lock();
        let age = cache.fetched_at.map(|at| at.elapsed());
        if !ipinfo_should_fetch(force, age) {
            return;
        }
        // Claim the hour before the request so overlapping callers wait.
        cache.fetched_at = Some(Instant::now());
    }
    let body = fetch_ipinfo();
    println!("ipinfo: {IPINFO_URL} {}", ipinfo_log_line(&body));
    let _ = io::stdout().flush();
    ipinfo_lock().body = body;
}

fn ipinfo_log_line(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(ip) = value.get("ip").and_then(|ip| ip.as_str()) {
            return format!("ip={ip}");
        }
    }
    let one_line = body.lines().next().unwrap_or(body);
    if one_line.chars().count() > 160 {
        let end = one_line
            .char_indices()
            .nth(160)
            .map(|(idx, _)| idx)
            .unwrap_or(one_line.len());
        format!("{}…", &one_line[..end])
    } else {
        one_line.to_string()
    }
}

fn format_ipinfo_section(age: Option<Duration>, body: &str) -> String {
    let fetched = match age {
        Some(age) => format!("{:.0}s ago", age.as_secs_f64()),
        None => "(not fetched)".to_string(),
    };
    let payload = if body.is_empty() {
        "(not fetched)"
    } else {
        body
    };
    format!("url: {IPINFO_URL}\nfetched: {fetched}\n{payload}\n")
}

fn ipinfo_section() -> String {
    let cache = ipinfo_lock();
    let age = cache.fetched_at.map(|at| at.elapsed());
    format_ipinfo_section(age, &cache.body)
}

fn ipinfo_json() -> IpinfoJson {
    let cache = ipinfo_lock();
    let fetched_seconds_ago = cache.fetched_at.map(|at| at.elapsed().as_secs());
    if cache.body.is_empty() {
        return IpinfoJson {
            url: IPINFO_URL,
            fetched_seconds_ago,
            data: None,
            error: fetched_seconds_ago.map(|_| "empty".to_string()),
        };
    }
    if cache.body.starts_with("(failed:") {
        return IpinfoJson {
            url: IPINFO_URL,
            fetched_seconds_ago,
            data: None,
            error: Some(cache.body.clone()),
        };
    }
    match serde_json::from_str::<serde_json::Value>(&cache.body) {
        Ok(data) => IpinfoJson {
            url: IPINFO_URL,
            fetched_seconds_ago,
            data: Some(data),
            error: None,
        },
        Err(err) => IpinfoJson {
            url: IPINFO_URL,
            fetched_seconds_ago,
            data: None,
            error: Some(err.to_string()),
        },
    }
}

#[derive(serde::Serialize)]
pub struct IpinfoJson {
    url: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetched_seconds_ago: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub const URL: &str = IPINFO_URL;
pub const REFRESH: Duration = IPINFO_REFRESH;

pub fn refresh() {
    refresh_ipinfo(false);
}

/// Fetch ipinfo now, even when the cached body is younger than an hour.
pub fn force_refresh() {
    refresh_ipinfo(true);
}

pub fn text() -> String {
    format!("=== ipinfo ===\n{}", ipinfo_section())
}

pub fn json() -> IpinfoJson {
    ipinfo_json()
}

#[cfg(test)]
mod tests {
    #[test]
    fn ipinfo_refreshes_only_once_an_hour() {
        let hour = std::time::Duration::from_secs(3600);
        assert!(super::ipinfo_refresh_due(None, hour));
        assert!(!super::ipinfo_refresh_due(
            Some(std::time::Duration::from_secs(3599)),
            hour
        ));
        assert!(super::ipinfo_refresh_due(Some(hour), hour));
        assert!(super::ipinfo_refresh_due(
            Some(std::time::Duration::from_secs(3601)),
            hour
        ));
        let fresh = Some(std::time::Duration::from_secs(1));
        assert!(!super::ipinfo_should_fetch(false, fresh));
        assert!(super::ipinfo_should_fetch(true, fresh));
        assert!(super::ipinfo_should_fetch(false, None));
    }

    #[test]
    fn ipinfo_section_shows_cached_body_and_age() {
        let body = super::format_ipinfo_section(
            Some(std::time::Duration::from_secs(12)),
            "{\n  \"ip\": \"203.0.113.5\"\n}",
        );
        assert!(body.contains("url: https://ipinfo.io/json"));
        assert!(body.contains("fetched: 12s ago"));
        assert!(body.contains("203.0.113.5"));
        let missing = super::format_ipinfo_section(None, "");
        assert!(missing.contains("(not fetched)"));
    }
}
