use super::start_ticks_from_stat;

#[test]
fn stat_starttime_is_field_22() {
    // pid (comm) then field 3..22. starttime is 22, including a comm with spaces.
    let stat = "1 (mem probe) S 0 1 1 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 123456 999 10";
    assert_eq!(start_ticks_from_stat(stat), Some(123456));
}

#[test]
fn cpu_dirs_follow_proc_self_cgroup() {
    let gen1 = "\
4:cpuset:/container0
3:cpuacct:/container0
2:memory:/container0
1:cpu:/container0
";
    let dirs = super::cpu_candidate_dirs(gen1);
    assert_eq!(dirs[0], "/sys/fs/cgroup/cpuset/container0");
    assert!(dirs.iter().any(|dir| dir == "/sys/fs/cgroup/cpu/container0"));
    assert!(dirs.iter().any(|dir| dir == "/sys/fs/cgroup/cpuacct/container0"));

    let gen2 = "\
3:cpuset:/
2:cpu,cpuacct:/
";
    let dirs = super::cpu_candidate_dirs(gen2);
    assert!(dirs.iter().any(|dir| dir == "/sys/fs/cgroup/cpu,cpuacct"));
    assert!(dirs.iter().any(|dir| dir == "/sys/fs/cgroup/cpu"));
    assert!(dirs.iter().any(|dir| dir == "/sys/fs/cgroup/cpuacct"));
}

#[test]
fn cpu_quota_parses_v1_and_v2() {
    assert_eq!(super::quota_from_cpu_max("max 100000"), Some("max".to_string()));
    assert_eq!(
        super::quota_from_cpu_max("200000 100000"),
        Some("2.000 cpu".to_string())
    );
    assert_eq!(super::quota_from_cfs("-1\n", "100000\n"), Some("max".to_string()));
    assert_eq!(
        super::quota_from_cfs("100000", "100000"),
        Some("1.000 cpu".to_string())
    );
}

#[test]
fn metadata_walk_joins_children_and_skips_credentials() {
    assert_eq!(
        super::metadata_child("/computeMetadata/v1/instance/", "service-accounts/"),
        "/computeMetadata/v1/instance/service-accounts/"
    );
    assert_eq!(
        super::metadata_skip_reason("/computeMetadata/v1/instance/service-accounts/default/token"),
        Some("credential")
    );
    assert_eq!(
        super::metadata_skip_reason("/computeMetadata/v1/instance/service-accounts/default/identity"),
        Some("credential")
    );
    assert_eq!(
        super::metadata_skip_reason("/computeMetadata/v1/instance/service-accounts/default/email"),
        None
    );
    assert_eq!(
        super::metadata_skip_reason("/computeMetadata/v1/instance/attributes/certificates/"),
        Some("certificate")
    );
    assert_eq!(
        super::metadata_skip_reason("/computeMetadata/v1/instance/attributes/sh-host-certificate"),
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
fn structured_helpers_parse_addresses_meminfo_and_cpuinfo() {
    let addr = super::parse_iface_addr("inet 169.254.8.1/16");
    assert_eq!(addr.family, "inet");
    assert_eq!(addr.address, "169.254.8.1");
    assert_eq!(addr.prefix, Some(16));
    let mem = super::parse_meminfo_kib(
        "MemTotal:       2048 kB\nMemFree:         512 kB\nMemAvailable:   1024 kB\nBuffers:         128 kB\nCached:          256 kB\n",
    );
    assert_eq!(mem.get("MemTotal"), Some(&2048));
    assert_eq!(mem.get("Cached"), Some(&256));
    let cpus = super::cpuinfo_json(
        "processor : 0\nmodel name : Test CPU\nflags : fpu hypervisor\nhypervisor : kvm\n",
    );
    assert_eq!(cpus.len(), 1);
    assert_eq!(cpus[0].processor, Some(0));
    assert_eq!(cpus[0].flags, vec!["fpu".to_string(), "hypervisor".to_string()]);
    let region = super::probe_field(
        "projects/100000000001/regions/us-central1".to_string(),
    );
    assert_eq!(region.value.as_deref(), Some("us-central1"));
    assert!(region.path.unwrap().contains("regions"));
    let failed = super::probe_field("(failed: HTTP/1.0 404 Not Found)".to_string());
    assert_eq!(failed.error.as_deref(), Some("HTTP/1.0 404 Not Found"));
    assert!(failed.value.is_none());
}

#[test]
fn egress_status_is_all_partial_or_failed() {
    assert_eq!(super::egress_status(4, 4), "all");
    assert_eq!(super::egress_status(1, 4), "partial");
    assert_eq!(super::egress_status(0, 4), "failed");
    assert_eq!(super::egress_status(0, 0), "failed");
}

#[test]
fn memory_json_uses_objects_and_arrays() {
    let egress = super::EgressReport {
        status: "all",
        ok: 1,
        total: 1,
        probes: Vec::new(),
    };
    let body = super::memory_report_json(&egress);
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
    assert!(value["network_interfaces"]["interfaces"].is_array(), "{body}");
    assert!(value["ipinfo"]["url"].is_string(), "{body}");
    assert_eq!(value["egress"]["status"], "all");
    assert!(value.get("uptime").unwrap().as_str().is_none());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memprobe_prefix_serves_the_same_routes() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, super::app()).await.unwrap();
    });

    let root = http_get(addr, "/");
    let prefixed = http_get(addr, "/memprobe");
    let slash = http_get(addr, "/memprobe/");
    let consume = http_get(addr, "/memprobe/consume");
    let missing = http_get(addr, "/memprobe/missing");

    assert!(root.contains("200") && root.ends_with("ok\n"), "{root}");
    assert!(prefixed.contains("200") && prefixed.ends_with("ok\n"), "{prefixed}");
    assert!(slash.contains("200") && slash.ends_with("ok\n"), "{slash}");
    assert!(
        consume.contains("200") && consume.contains("usage: /consume?"),
        "{consume}"
    );
    assert!(missing.contains("404"), "{missing}");
}
