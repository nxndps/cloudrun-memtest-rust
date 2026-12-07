use axum::extract::{Query, RawQuery};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use futures::stream::Stream;
use std::convert::Infallible;
use std::fs;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::sleep;

static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[derive(serde::Deserialize)]
struct ConsumeParams {
    mb: Option<usize>,
    hold: Option<u64>,
    block: Option<usize>,
    rate: Option<f64>,
    proc: Option<u8>,
}

fn memory_report(headers: &[(String, String)], egress: &egress::Report) -> String {
    let mut b = String::new();
    b.push_str(&metadata::instance_text());
    b.push_str(&uptime::text());
    b.push_str(&memory::text());
    b.push_str(&processes::text());
    b.push_str(&cgroup::text());
    b.push_str(&environment::text());
    b.push_str(&metadata::service_text());
    b.push_str(&network::text());
    b.push_str(&ipinfo::text());
    b.push_str(&authinfo::text(header_pairs(headers)));
    b.push_str(&egress::format_report(egress));
    b
}

fn header_pairs(headers: &[(String, String)]) -> impl Iterator<Item = (&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
}

fn request_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let text = match value.to_str() {
                Ok(text) => text.to_string(),
                Err(_) => format!("<non-utf8 len={}>", value.len()),
            };
            (name.as_str().to_string(), text)
        })
        .collect()
}

fn memory_report_json(headers: &[(String, String)], egress: &egress::Report) -> String {
    #[derive(serde::Serialize)]
    struct MemJson<'a> {
        instance: metadata::Instance,
        uptime: uptime::UptimeJson,
        memory: memory::MemoryJson,
        processes: Vec<processes::ProcessJson>,
        cgroup: cgroup::CgroupJson,
        environment: environment::EnvironmentJson,
        metadata: Vec<metadata::MetadataItemJson>,
        network_interfaces: network::NetworkJson,
        ipinfo: ipinfo::IpinfoJson,
        auth: authinfo::AuthJson,
        egress: &'a egress::Report,
    }

    let value = MemJson {
        instance: metadata::instance(),
        uptime: uptime::json(),
        memory: memory::json(),
        processes: processes::json(),
        cgroup: cgroup::json(),
        environment: environment::json(),
        metadata: metadata::items(),
        network_interfaces: network::json(),
        ipinfo: ipinfo::json(),
        auth: authinfo::json(header_pairs(headers)),
        egress,
    };
    match serde_json::to_string_pretty(&value) {
        Ok(body) => format!("{body}\n"),
        Err(err) => format!("{{\"error\":\"{err}\"}}\n"),
    }
}

/// JSON when the request asks for it: `Accept: application/json`, `?format=json`, or `?json`.
fn wants_json(headers: &HeaderMap, query: Option<&str>) -> bool {
    if let Some(query) = query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = value.trim();
            if key == "format" && value.eq_ignore_ascii_case("json") {
                return true;
            }
            if key == "json" && !matches!(value, "0" | "false" | "no") {
                return true;
            }
        }
    }
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|part| {
                part.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
        })
}

#[derive(Clone, Copy, Default)]
struct NoCache {
    egress: bool,
    ipinfo: bool,
}

/// `nocache=egress`, `nocache=ipinfo`, `nocache=egress,ipinfo`, or `nocache=[egress,ipinfo]`.
/// A bare `nocache` refreshes both. Unknown names are ignored.
fn nocache(query: Option<&str>) -> NoCache {
    let mut selected = NoCache::default();
    let Some(query) = query else {
        return selected;
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key != "nocache" {
            continue;
        }
        let value = query_component(value);
        let value = value.trim().trim_matches(|c| c == '[' || c == ']');
        if value.is_empty() {
            selected.egress = true;
            selected.ipinfo = true;
            continue;
        }
        for part in value.split(',') {
            match part
                .trim()
                .trim_matches(|c| c == '[' || c == ']')
                .to_ascii_lowercase()
                .as_str()
            {
                "egress" => selected.egress = true,
                "ipinfo" => selected.ipinfo = true,
                _ => {}
            }
        }
    }
    selected
}

fn query_component(value: &str) -> String {
    let mut out = String::new();
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(' '),
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    if byte.is_ascii() {
                        out.push(byte as char);
                        index += 3;
                        continue;
                    }
                }
                out.push('%');
            }
            byte => out.push(byte as char),
        }
        index += 1;
    }
    out
}

async fn egress_report(force: bool) -> egress::Report {
    if force {
        egress::forced_report().await
    } else {
        egress::cached_report().await
    }
}

struct HelpEndpoint {
    method: &'static str,
    path: &'static str,
    description: &'static str,
}

struct HelpParameter {
    name: &'static str,
    endpoint: &'static str,
    default_value: &'static str,
    description: &'static str,
}

const HELP_ENDPOINTS: &[HelpEndpoint] = &[
    HelpEndpoint {
        method: "GET",
        path: "/",
        description: "Answer ok. JSON adds egress status, probes, and probe timestamps.",
    },
    HelpEndpoint {
        method: "GET",
        path: "/mem",
        description: "Report memory, processes, cgroup, metadata, network, ipinfo, redacted auth headers, and egress.",
    },
    HelpEndpoint {
        method: "GET",
        path: "/consume",
        description: "Allocate memory and stream progress. mb is required.",
    },
    HelpEndpoint {
        method: "GET",
        path: "/exitnow",
        description: "Answer exiting, then stop the process so Cloud Run starts a new instance.",
    },
    HelpEndpoint {
        method: "GET",
        path: "/healthz/ready",
        description: "200 when EGRESS_READY is met. all requires every probe. partial allows a partial result. any returns 200 immediately. Otherwise 500 with the probe JSON.",
    },
    HelpEndpoint {
        method: "GET",
        path: "/healthz/alive",
        description: "200 as soon as the process can answer. Does not check egress.",
    },
    HelpEndpoint {
        method: "GET",
        path: "/help",
        description: "These instructions and parameters.",
    },
];

const HELP_PARAMETERS: &[HelpParameter] = &[
    HelpParameter {
        name: "mb",
        endpoint: "/consume",
        default_value: "required",
        description: "MiB to allocate, from 1 to 8192. Omit it and the response is the usage text.",
    },
    HelpParameter {
        name: "hold",
        endpoint: "/consume",
        default_value: "0",
        description: "Seconds to hold the allocation after the last segment.",
    },
    HelpParameter {
        name: "block",
        endpoint: "/consume",
        default_value: "mb/10, rounded up",
        description: "MiB per segment. The value is capped at mb.",
    },
    HelpParameter {
        name: "rate",
        endpoint: "/consume",
        default_value: "0.05",
        description: "Seconds between segments. 0 allocates the next segment immediately. Must be finite and >= 0.",
    },
    HelpParameter {
        name: "proc",
        endpoint: "/consume",
        default_value: "0",
        description: "1 allocates in a child process. The server stays up if that child is killed.",
    },
    HelpParameter {
        name: "format",
        endpoint: "any",
        default_value: "text",
        description: "format=json asks for a JSON body.",
    },
    HelpParameter {
        name: "json",
        endpoint: "any",
        default_value: "text",
        description: "Present, or json=1, asks for JSON. json=0, false, or no stays text.",
    },
    HelpParameter {
        name: "nocache",
        endpoint: "/, /mem",
        default_value: "cached",
        description: "egress, ipinfo, or egress,ipinfo. Forces a fresh probe or ipinfo fetch. / and /healthz/ready refresh egress. /mem refreshes either or both. A bare nocache refreshes both.",
    },
];

fn help_text() -> String {
    let mut out = String::from(
        "memprobe\n\n\
         The same paths are served under /memprobe.\n\
         Text is the default. JSON is requested with Accept: application/json, \
         ?format=json, or ?json. Accept: */* stays text.\n\n\
         Endpoints:\n",
    );
    for endpoint in HELP_ENDPOINTS {
        out.push_str(&format!(
            "  {method:<4} {path:<16} {description}\n",
            method = endpoint.method,
            path = endpoint.path,
            description = endpoint.description
        ));
    }
    out.push_str("\nParameters:\n");
    for parameter in HELP_PARAMETERS {
        out.push_str(&format!(
            "  {name:<6} {endpoint:<12} default {default_value}\n    {description}\n",
            name = parameter.name,
            endpoint = parameter.endpoint,
            default_value = parameter.default_value,
            description = parameter.description
        ));
    }
    out.push_str("\nExample:\n  curl -N \"$URL/consume?mb=500&hold=30&block=50&rate=1\"\n");
    out
}

fn help_json() -> String {
    #[derive(serde::Serialize)]
    struct HelpJson<'a> {
        endpoints: &'a [HelpJsonEndpoint<'a>],
        parameters: &'a [HelpJsonParameter<'a>],
    }
    #[derive(serde::Serialize)]
    struct HelpJsonEndpoint<'a> {
        method: &'a str,
        path: &'a str,
        description: &'a str,
    }
    #[derive(serde::Serialize)]
    struct HelpJsonParameter<'a> {
        name: &'a str,
        endpoint: &'a str,
        default: &'a str,
        description: &'a str,
    }
    let endpoints: Vec<HelpJsonEndpoint> = HELP_ENDPOINTS
        .iter()
        .map(|endpoint| HelpJsonEndpoint {
            method: endpoint.method,
            path: endpoint.path,
            description: endpoint.description,
        })
        .collect();
    let parameters: Vec<HelpJsonParameter> = HELP_PARAMETERS
        .iter()
        .map(|parameter| HelpJsonParameter {
            name: parameter.name,
            endpoint: parameter.endpoint,
            default: parameter.default_value,
            description: parameter.description,
        })
        .collect();
    match serde_json::to_string_pretty(&HelpJson {
        endpoints: &endpoints,
        parameters: &parameters,
    }) {
        Ok(body) => format!("{body}\n"),
        Err(err) => format!("{{\"error\":\"{err}\"}}\n"),
    }
}

async fn help_handler(headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    text_or_json(
        wants_json(&headers, query.as_deref()),
        help_text(),
        help_json(),
    )
}

fn text_or_json(json: bool, text: String, json_body: String) -> Response {
    if json {
        (
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            json_body,
        )
            .into_response()
    } else {
        text.into_response()
    }
}

async fn root_handler(headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    let egress = egress_report(nocache(query.as_deref()).egress).await;
    let json_body = {
        #[derive(serde::Serialize)]
        struct RootJson<'a> {
            status: &'static str,
            egress: &'a str,
            probes: &'a [egress::Probe],
            last_probe_age_ms: u64,
            first_probe_startup_ms: u64,
            last_probe_epoch_s: u64,
        }
        match serde_json::to_string(&RootJson {
            status: "ok",
            egress: egress.status,
            probes: &egress.probes,
            last_probe_age_ms: egress.last_probe_age_ms,
            first_probe_startup_ms: egress.first_probe_startup_ms,
            last_probe_epoch_s: egress.last_probe_epoch_s,
        }) {
            Ok(body) => format!("{body}\n"),
            Err(_) => format!(
                "{{\"status\":\"ok\",\"egress\":\"{}\",\"last_probe_age_ms\":{},\"first_probe_startup_ms\":{},\"last_probe_epoch_s\":{}}}\n",
                egress.status,
                egress.last_probe_age_ms,
                egress.first_probe_startup_ms,
                egress.last_probe_epoch_s
            ),
        }
    };
    // Text stays `ok` so exit-and-check.py still matches the body.
    text_or_json(
        wants_json(&headers, query.as_deref()),
        "ok\n".to_string(),
        json_body,
    )
}

struct ReadyOutcome {
    status: StatusCode,
    body: String,
}

async fn ready_outcome(configured: Option<&str>, force_egress: bool) -> ReadyOutcome {
    // `any` answers before the probe cache unless nocache=egress. A cold `all`
    // or `partial` check waits.
    let (status, required, report, setting_error) = match egress::ready_requirement(configured) {
        Ok(egress::ReadyRequirement::Any) if !force_egress => (
            StatusCode::OK,
            egress::ReadyRequirement::Any.as_str(),
            egress::current_report(),
            None,
        ),
        Ok(requirement) => {
            let report = egress_report(force_egress).await;
            let status = if egress::is_ready(requirement, report.status) {
                StatusCode::OK
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, requirement.as_str(), report, None)
        }
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid",
            egress_report(force_egress).await,
            Some(err),
        ),
    };
    ReadyOutcome {
        status,
        body: ready_body(required, &report, setting_error),
    }
}

fn ready_body(required: &str, report: &egress::Report, setting_error: Option<String>) -> String {
    #[derive(serde::Serialize)]
    struct ReadyJson<'a> {
        required: &'a str,
        egress: &'a str,
        ok: usize,
        total: usize,
        probes: &'a [egress::Probe],
        last_probe_age_ms: u64,
        first_probe_startup_ms: u64,
        last_probe_epoch_s: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    }
    let error = setting_error.or_else(|| report.error.clone());
    serde_json::to_string(&ReadyJson {
        required,
        egress: report.status,
        ok: report.ok,
        total: report.total,
        probes: &report.probes,
        last_probe_age_ms: report.last_probe_age_ms,
        first_probe_startup_ms: report.first_probe_startup_ms,
        last_probe_epoch_s: report.last_probe_epoch_s,
        error,
    })
    .map(|body| format!("{body}\n"))
    .unwrap_or_else(|_| {
        format!(
            "{{\"required\":\"{required}\",\"egress\":\"{}\",\"last_probe_age_ms\":{},\"first_probe_startup_ms\":{},\"last_probe_epoch_s\":{},\"error\":\"encode failed\"}}\n",
            report.status,
            report.last_probe_age_ms,
            report.first_probe_startup_ms,
            report.last_probe_epoch_s
        )
    })
}

async fn alive_handler() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        "{\"status\":\"alive\"}\n",
    )
        .into_response()
}

async fn ready_handler(RawQuery(query): RawQuery) -> Response {
    let configured = std::env::var("EGRESS_READY").ok();
    let outcome = ready_outcome(configured.as_deref(), nocache(query.as_deref()).egress).await;
    (
        outcome.status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        outcome.body,
    )
        .into_response()
}

async fn mem_handler(headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    let json = wants_json(&headers, query.as_deref());
    let headers = request_headers(&headers);
    let refresh = nocache(query.as_deref());
    let ipinfo_refresh = if refresh.ipinfo {
        Some(tokio::task::spawn_blocking(ipinfo::force_refresh))
    } else {
        None
    };
    let egress = egress_report(refresh.egress).await;
    if let Some(task) = ipinfo_refresh {
        let _ = task.await;
    }
    let body = tokio::task::spawn_blocking(move || {
        if json {
            memory_report_json(&headers, &egress)
        } else {
            memory_report(&headers, &egress)
        }
    })
    .await
    .unwrap_or_else(|_| {
        if json {
            "{\"error\":\"report failed\"}".to_string()
        } else {
            "error\n".to_string()
        }
    });
    if json {
        (
            [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
            body,
        )
            .into_response()
    } else {
        body.into_response()
    }
}

struct ConsumeJob {
    mb: usize,
    hold_secs: u64,
    block_mb: usize,
    rate_secs: f64,
}

fn run_consume(job: ConsumeJob, mut emit: impl FnMut(String) -> bool) {
    let ConsumeJob {
        mb,
        hold_secs,
        block_mb,
        rate_secs,
    } = job;
    let pace = Duration::from_secs_f64(rate_secs);
    let segment_mb = if block_mb > 0 {
        block_mb.min(mb)
    } else {
        (mb + 9) / 10
    };
    let num_segments = (mb + segment_mb - 1) / segment_mb;
    if !emit(format!(
        "start: pid={} allocating {mb} MiB in {num_segments} segments of ~{segment_mb} MiB, {rate_secs}s between segments, then holding for {hold_secs}s\n",
        std::process::id()
    )) {
        return;
    }

    let mut held: Vec<Vec<u8>> = Vec::new();
    let mut allocated = 0usize;
    let mut seg = 0usize;
    alloc_log(&format!(
        "start mb={mb} segments={num_segments} segment_mb={segment_mb} hold={hold_secs}s rate={rate_secs}s rss={} kB",
        rss_kib()
    ));

    while allocated < mb {
        seg += 1;
        let this_mb = segment_mb.min(mb - allocated);
        let size = this_mb * 1024 * 1024;
        alloc_log(&format!(
            "segment {seg}/{num_segments}: reserving {this_mb} MiB rss={} kB",
            rss_kib()
        ));
        let mut chunk = Vec::<u8>::with_capacity(size);
        alloc_log(&format!(
            "segment {seg}/{num_segments}: reserved capacity {size} bytes rss={} kB",
            rss_kib()
        ));
        let step = 1024 * 1024;
        let mut filled = 0usize;
        while filled < size {
            let next = (filled + step).min(size);
            alloc_log(&format!(
                "segment {seg}/{num_segments}: touching {}/{} MiB rss={} kB",
                next / step,
                this_mb,
                rss_kib()
            ));
            chunk.resize(next, 1);
            filled = next;
            alloc_log(&format!(
                "segment {seg}/{num_segments}: touched {}/{} MiB rss={} kB",
                filled / step,
                this_mb,
                rss_kib()
            ));
        }
        held.push(chunk);
        allocated += this_mb;
        alloc_log(&format!(
            "segment {seg}/{num_segments}: kept {this_mb} MiB total {allocated}/{mb} MiB rss={} kB",
            rss_kib()
        ));
        if !emit(format!(
            "segment {seg}/{num_segments}: allocated {this_mb} MiB (total {allocated}/{mb} MiB) rss={} kB signal={}\n",
            rss_kib(),
            last_signal_name()
        )) {
            return;
        }
        if allocated < mb && !pace.is_zero() {
            std::thread::sleep(pace);
        }
    }

    alloc_log(&format!(
        "allocation complete: {allocated} MiB rss={} kB",
        rss_kib()
    ));
    if !emit(format!(
        "allocation complete: {allocated} MiB held. holding for {hold_secs}s...\n"
    )) {
        return;
    }

    if hold_secs > 0 {
        for s in 1..=hold_secs {
            alloc_log(&format!("holding {s}/{hold_secs}s rss={} kB", rss_kib()));
            std::thread::sleep(Duration::from_secs(1));
            if !emit(format!(
                "holding: {s}/{hold_secs}s — {allocated} MiB still resident signal={}\n",
                last_signal_name()
            )) {
                return;
            }
        }
    }

    alloc_log(&format!("releasing {allocated} MiB"));
    drop(held);
    alloc_log(&format!("released {allocated} MiB rss={} kB", rss_kib()));
    let _ = emit(format!(
        "done: released {allocated} MiB signal={}\n",
        last_signal_name()
    ));
}

fn consume_worker() -> i32 {
    let Some(mb) = std::env::var("MEMPROBE_MB")
        .ok()
        .and_then(|value| value.parse().ok())
    else {
        println!("worker: missing MEMPROBE_MB");
        let _ = io::stdout().flush();
        return 2;
    };
    let hold_secs = std::env::var("MEMPROBE_HOLD")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let block_mb = std::env::var("MEMPROBE_BLOCK")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let rate_secs = std::env::var("MEMPROBE_RATE")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.05);
    if mb == 0 || mb > 8192 || !rate_secs.is_finite() || rate_secs < 0.0 {
        println!("worker: refusing mb={mb} rate={rate_secs}");
        let _ = io::stdout().flush();
        return 2;
    }
    run_consume(
        ConsumeJob {
            mb,
            hold_secs,
            block_mb,
            rate_secs,
        },
        |line| {
            print!("{line}");
            let _ = io::stdout().flush();
            true
        },
    );
    0
}

async fn consume_handler(
    Query(params): Query<ConsumeParams>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mb = params.mb.unwrap_or(0);
    let hold_secs = params.hold.unwrap_or(0);
    let block_mb = params.block.unwrap_or(0);
    let rate_secs = params.rate.unwrap_or(0.05);
    let separate = params.proc.unwrap_or(0) != 0;

    let stream = async_stream::stream! {
        if mb == 0 {
            yield Ok(Event::default().data(
                "usage: /consume?mb=N&hold=SECONDS&block=M&rate=SECONDS&proc=1\n  block = allocation size per segment in MiB (default: mb/10)\n  rate  = seconds between segments (default: 0.05)\n  proc  = 1 allocates in a child process (default: 0)\n",
            ));
            return;
        }
        if mb > 8192 {
            yield Ok(Event::default().data("refusing > 8192 MiB\n"));
            return;
        }
        if Duration::try_from_secs_f64(rate_secs).is_err() {
            yield Ok(Event::default().data(
                "rate must be a finite number of seconds >= 0\n",
            ));
            return;
        }

        let job = ConsumeJob {
            mb,
            hold_secs,
            block_mb,
            rate_secs,
        };

        if separate {
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(err) => {
                    yield Ok(Event::default().data(format!("worker: current_exe failed: {err}\n")));
                    return;
                }
            };
            let mut child = match Command::new(exe)
                .env("MEMPROBE_CONSUME_WORKER", "1")
                .env("MEMPROBE_MB", mb.to_string())
                .env("MEMPROBE_HOLD", hold_secs.to_string())
                .env("MEMPROBE_BLOCK", block_mb.to_string())
                .env("MEMPROBE_RATE", rate_secs.to_string())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(child) => child,
                Err(err) => {
                    yield Ok(Event::default().data(format!("worker: spawn failed: {err}\n")));
                    return;
                }
            };
            let pid = child.id().unwrap_or(0);
            yield Ok(Event::default().data(format!("worker: started pid {pid}\n")));
            let stdout = child.stdout.take().expect("piped stdout");
            let mut lines = BufReader::new(stdout).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        println!("{line}");
                        let _ = io::stdout().flush();
                        yield Ok(Event::default().data(format!("{line}\n")));
                    }
                    Ok(None) => break,
                    Err(err) => {
                        yield Ok(Event::default().data(format!("worker: read failed: {err}\n")));
                        break;
                    }
                }
            }
            match child.wait().await {
                Ok(status) => {
                    if let Some(sig) = status.signal() {
                        let line = format!("worker: exited signal {} ({sig})\n", signal_name(sig));
                        println!("{}", line.trim_end());
                        let _ = io::stdout().flush();
                        yield Ok(Event::default().data(line));
                    } else if status.code() != Some(0) {
                        let code = status.code().unwrap_or(-1);
                        let line = format!("worker: exited code {code}\n");
                        println!("{}", line.trim_end());
                        let _ = io::stdout().flush();
                        yield Ok(Event::default().data(line));
                    }
                }
                Err(err) => {
                    yield Ok(Event::default().data(format!("worker: wait failed: {err}\n")));
                }
            }
        } else {
            let (tx, mut rx) = tokio::sync::mpsc::channel(32);
            tokio::task::spawn_blocking(move || {
                run_consume(job, |line| tx.blocking_send(line).is_ok());
            });
            while let Some(line) = rx.recv().await {
                yield Ok(Event::default().data(line));
            }
        }
    };

    Sse::new(stream)
}

fn rss_kib() -> u64 {
    let Ok(text) = fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("VmRSS:") else {
            continue;
        };
        return rest
            .split_whitespace()
            .next()
            .unwrap_or("0")
            .parse()
            .unwrap_or(0);
    }
    0
}

fn last_signal_name() -> &'static str {
    signal_name(LAST_SIGNAL.load(Ordering::Relaxed))
}

fn signal_name(sig: i32) -> &'static str {
    match sig {
        0 => "none",
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        _ => "SIG?",
    }
}

fn should_reraise(sig: libc::c_int) -> bool {
    matches!(
        sig,
        libc::SIGHUP
            | libc::SIGINT
            | libc::SIGQUIT
            | libc::SIGILL
            | libc::SIGTRAP
            | libc::SIGABRT
            | libc::SIGBUS
            | libc::SIGFPE
            | libc::SIGSEGV
            | libc::SIGTERM
            | libc::SIGXCPU
            | libc::SIGXFSZ
    )
}

fn write_raw(fd: libc::c_int, bytes: &[u8]) {
    unsafe {
        libc::write(fd, bytes.as_ptr().cast(), bytes.len());
    }
}

extern "C" fn handle_signal(sig: libc::c_int) {
    LAST_SIGNAL.store(sig, Ordering::Relaxed);
    let name = signal_name(sig).as_bytes();
    let mut number = [0u8; 8];
    let mut value = sig.unsigned_abs();
    let mut digits = 0usize;
    if value == 0 {
        number[0] = b'0';
        digits = 1;
    } else {
        while value > 0 && digits < number.len() {
            number[digits] = b'0' + (value % 10) as u8;
            value /= 10;
            digits += 1;
        }
    }
    for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        write_raw(fd, b"signal: ");
        write_raw(fd, name);
        write_raw(fd, b" ");
        for index in (0..digits).rev() {
            write_raw(fd, &number[index..index + 1]);
        }
        write_raw(fd, b"\n");
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        if should_reraise(sig) {
            libc::raise(sig);
        }
    }
}

fn install_signal_handlers() {
    const SIGNALS: &[libc::c_int] = &[
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGABRT,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGUSR1,
        libc::SIGSEGV,
        libc::SIGUSR2,
        libc::SIGPIPE,
        libc::SIGALRM,
        libc::SIGTERM,
        libc::SIGXCPU,
        libc::SIGXFSZ,
    ];
    unsafe {
        for &sig in SIGNALS {
            libc::signal(sig, handle_signal as *const () as libc::sighandler_t);
        }
    }
    println!("signals: handlers installed; SIGKILL (9) and SIGSTOP cannot be caught");
    let _ = io::stdout().flush();
}

fn app() -> Router {
    let routes = Router::new()
        .route("/", get(root_handler))
        .route("/mem", get(mem_handler))
        .route("/consume", get(consume_handler))
        .route("/exitnow", get(exit_handler))
        .route("/healthz/ready", get(ready_handler))
        .route("/healthz/alive", get(alive_handler))
        .route("/help", get(help_handler));
    // Axum's nest matches `/memprobe` but not `/memprobe/`.
    routes
        .clone()
        .nest("/memprobe", routes)
        .route("/memprobe/", get(root_handler))
}

fn alloc_log(message: &str) {
    println!("alloc: {message} signal={}", last_signal_name());
    let _ = io::stdout().flush();
}

async fn exit_handler(headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    println!("exitnow: terminating pid {}", std::process::id());
    let _ = io::stdout().flush();
    // Let this response leave before the process disappears.
    tokio::spawn(async {
        sleep(Duration::from_millis(200)).await;
        std::process::exit(0);
    });
    text_or_json(
        wants_json(&headers, query.as_deref()),
        "exiting\n".to_string(),
        "{\"status\":\"exiting\"}\n".to_string(),
    )
}

#[tokio::main]
async fn main() {
    egress::note_process_start();
    uptime::note_process_start();
    install_signal_handlers();
    println!("memprobe starting (pid {})", std::process::id());
    let _ = io::stdout().flush();

    if std::env::var("MEMPROBE_CONSUME_WORKER").ok().as_deref() == Some("1") {
        std::process::exit(consume_worker());
    }

    // Probe before the ipinfo fetch so the first check is not stuck behind it.
    egress::start();

    println!("ipinfo: fetching {}", ipinfo::URL);
    let _ = io::stdout().flush();
    tokio::task::spawn_blocking(ipinfo::refresh)
        .await
        .unwrap_or_else(|err| println!("ipinfo: refresh task failed: {err}"));
    tokio::spawn(async {
        loop {
            sleep(ipinfo::REFRESH).await;
            if let Err(err) = tokio::task::spawn_blocking(ipinfo::refresh).await {
                println!("ipinfo: refresh task failed: {err}");
            }
        }
    });

    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".to_string());
    let addr = format!("0.0.0.0:{port}");

    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    println!("listening on {addr} (HTTP/1.1 and HTTP/2 cleartext h2c)");
    axum::serve(listener, app()).await.expect("serve");
}

#[cfg(test)]
mod tests;
