#[test]
fn json_is_opt_in_from_accept_or_query() {
    use axum::http::HeaderMap;

    let mut headers = HeaderMap::new();
    assert!(!super::wants_json(&headers, None));
    assert!(!super::wants_json(&headers, Some("")));
    assert!(!super::wants_json(&headers, Some("json=0")));
    assert!(!super::wants_json(&headers, Some("format=text")));
    assert!(super::wants_json(&headers, Some("format=json")));
    assert!(super::wants_json(&headers, Some("json")));
    assert!(super::wants_json(&headers, Some("json=1&mb=10")));

    headers.insert(
        axum::http::header::ACCEPT,
        "text/plain, application/json;q=0.9".parse().unwrap(),
    );
    assert!(super::wants_json(&headers, None));
    headers.insert(axum::http::header::ACCEPT, "*/*".parse().unwrap());
    assert!(!super::wants_json(&headers, None));
}

#[test]
fn memory_json_uses_objects_and_arrays() {
    let egress = egress::Report {
        status: "all",
        ok: 1,
        total: 1,
        probes: Vec::new(),
        last_probe_age_ms: 500,
        first_probe_startup_ms: 5,
        last_probe_epoch_s: 1_700_000_000,
        error: None,
    };
    let body = super::memory_report_json(&[], &egress);
    let text = super::memory_report(&[], &egress);
    assert!(text.contains("=== auth ==="), "{text}");
    assert!(text.contains("header authorization: absent"), "{text}");
    let value: serde_json::Value = serde_json::from_str(&body).expect(&body);
    assert!(value["instance"].is_object(), "{body}");
    assert!(value["uptime"]["container_seconds"].is_number(), "{body}");
    assert!(value["memory"]["free"]["total_mib"].is_number(), "{body}");
    assert!(value["memory"]["meminfo_kib"].is_object(), "{body}");
    assert!(value["processes"].is_array(), "{body}");
    assert!(value["cgroup"]["hierarchies"].is_array(), "{body}");
    assert!(value["cgroup"]["cpu"]["files"].is_array(), "{body}");
    assert!(value["environment"]["cpus"].is_array(), "{body}");
    assert!(value["environment"]["dmi"].is_object(), "{body}");
    assert!(value["metadata"].is_array(), "{body}");
    assert!(
        value["network_interfaces"]["interfaces"].is_array(),
        "{body}"
    );
    assert!(value["ipinfo"]["url"].is_string(), "{body}");
    assert!(value["auth"]["headers"].is_array(), "{body}");
    let authorization = value["auth"]["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["name"] == "authorization")
        .unwrap();
    assert_eq!(authorization["present"], false);
    assert_eq!(value["egress"]["status"], "all");
    assert_eq!(value["egress"]["last_probe_age_ms"], 500);
    assert_eq!(value["egress"]["first_probe_startup_ms"], 5);
    assert_eq!(value["egress"]["last_probe_epoch_s"], 1_700_000_000);
    assert!(value.get("uptime").unwrap().as_str().is_none());
}

#[test]
fn non_utf8_token_header_is_not_copied() {
    use axum::http::{HeaderMap, HeaderName, HeaderValue};

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("authorization"),
        HeaderValue::from_bytes(b"Bearer \xff\xfe secret-bytes").unwrap(),
    );
    let pairs = super::request_headers(&headers);
    assert_eq!(pairs.len(), 1);
    assert!(pairs[0].1.starts_with("<non-utf8 len="), "{}", pairs[0].1);
    assert!(!pairs[0].1.contains("secret-bytes"));
    let report = authinfo::text(
        pairs
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    assert!(report.contains("redacted="), "{report}");
    assert!(!report.contains("secret-bytes"), "{report}");
}

fn http_get(addr: std::net::SocketAddr, path: &str) -> String {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(8)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).unwrap();
    buf
}

#[test]
fn nocache_selects_egress_ipinfo_or_both() {
    assert!(!super::nocache(None).egress);
    assert!(!super::nocache(Some("format=json")).ipinfo);
    let both = super::nocache(Some("nocache=egress,ipinfo"));
    assert!(both.egress && both.ipinfo);
    let brackets = super::nocache(Some("nocache=[egress,ipinfo]"));
    assert!(brackets.egress && brackets.ipinfo);
    let spaced = super::nocache(Some("nocache=[egress, ipinfo]"));
    assert!(spaced.egress && spaced.ipinfo);
    let encoded = super::nocache(Some("nocache=egress%2Cipinfo"));
    assert!(encoded.egress && encoded.ipinfo);
    let one = super::nocache(Some("nocache=IPINFO&format=json"));
    assert!(!one.egress && one.ipinfo);
    let repeated = super::nocache(Some("nocache=egress&nocache=ipinfo"));
    assert!(repeated.egress && repeated.ipinfo);
    let unknown = super::nocache(Some("nocache=other"));
    assert!(!unknown.egress && !unknown.ipinfo);
    let bare = super::nocache(Some("nocache"));
    assert!(bare.egress && bare.ipinfo);
}

#[tokio::test]
async fn ready_any_returns_200_without_waiting_for_probes() {
    let started = std::time::Instant::now();
    let outcome = super::ready_outcome(Some("any"), false).await;
    assert!(
        started.elapsed() < std::time::Duration::from_millis(200),
        "ready:any took {:?}",
        started.elapsed()
    );
    assert_eq!(outcome.status, axum::http::StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&outcome.body).expect(&outcome.body);
    assert_eq!(value["required"], "any");
    assert!(value["probes"].is_array(), "{}", outcome.body);
    assert!(value["egress"].is_string(), "{}", outcome.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memprobe_prefix_serves_the_same_routes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, super::app()).await.unwrap();
    });

    let root = http_get(addr, "/");
    let root_json = http_get(addr, "/?format=json");
    let prefixed = http_get(addr, "/memprobe");
    let slash = http_get(addr, "/memprobe/");
    let consume = http_get(addr, "/memprobe/consume");
    let missing = http_get(addr, "/memprobe/missing");
    let ready = http_get(addr, "/healthz/ready");
    let prefixed_ready = http_get(addr, "/memprobe/healthz/ready");
    let alive = http_get(addr, "/healthz/alive");
    let prefixed_alive = http_get(addr, "/memprobe/healthz/alive");
    let help = http_get(addr, "/help");
    let prefixed_help = http_get(addr, "/memprobe/help");
    let help_json = http_get(addr, "/help?format=json");

    assert!(root.contains("200") && root.ends_with("ok\n"), "{root}");
    assert!(root_json.contains("200"), "{root_json}");
    assert!(root_json.contains("\"last_probe_age_ms\""), "{root_json}");
    assert!(
        root_json.contains("\"first_probe_startup_ms\""),
        "{root_json}"
    );
    assert!(root_json.contains("\"last_probe_epoch_s\""), "{root_json}");
    assert!(
        root_json.contains("\"last_state_transition_epoch_ms\""),
        "{root_json}"
    );
    assert!(
        prefixed.contains("200") && prefixed.ends_with("ok\n"),
        "{prefixed}"
    );
    assert!(slash.contains("200") && slash.ends_with("ok\n"), "{slash}");
    assert!(
        consume.contains("200") && consume.contains("usage: /consume?"),
        "{consume}"
    );
    assert!(missing.contains("404"), "{missing}");
    for response in [ready, prefixed_ready] {
        let status = response.lines().next().unwrap_or("");
        assert!(
            status.starts_with("HTTP/1.1 200") || status.starts_with("HTTP/1.1 500"),
            "{response}"
        );
        assert!(response.contains("\"probes\""), "{response}");
        assert!(response.contains("\"last_probe_age_ms\""), "{response}");
        assert!(
            response.contains("\"first_probe_startup_ms\""),
            "{response}"
        );
        assert!(response.contains("\"last_probe_epoch_s\""), "{response}");
        assert!(
            response.contains("\"last_state_transition_epoch_ms\""),
            "{response}"
        );
    }
    for response in [alive, prefixed_alive] {
        let status = response.lines().next().unwrap_or("");
        assert!(status.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"status\":\"alive\""), "{response}");
        assert!(!response.contains("\"probes\""), "{response}");
    }
    for response in [help, prefixed_help] {
        assert!(response.contains("200"), "{response}");
        assert!(response.contains("/consume"), "{response}");
        assert!(response.contains("mb"), "{response}");
        assert!(response.contains("8192"), "{response}");
        assert!(response.contains("nocache"), "{response}");
    }
    assert!(help_json.contains("200"), "{help_json}");
    assert!(help_json.contains("\"parameters\""), "{help_json}");
    assert!(help_json.contains("\"/healthz/ready\""), "{help_json}");
    assert!(help_json.contains("\"/healthz/alive\""), "{help_json}");
}
