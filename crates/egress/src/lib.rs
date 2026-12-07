//! Outbound connectivity probes, cached for one minute.

use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

const BUDGET: Duration = Duration::from_secs(2);
const REFRESH: Duration = Duration::from_secs(60);
const DNS_QUERY: &[u8] = &[
    0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, b'd', b'i', b'a',
    b'l', b'p', b'a', b'd', 0x03, b'c', b'o', b'm', 0x00, 0x00, 0x01, 0x00, 0x01,
];

#[derive(Clone)]
enum Proto {
    Tcp,
    Udp,
    Http {
        host: String,
        path: String,
        allowed: Vec<u16>,
    },
}

#[derive(Clone)]
struct Target {
    ip: String,
    port: u16,
    proto: Proto,
}

#[derive(Clone, serde::Serialize)]
pub struct Probe {
    pub proto: &'static str,
    pub ip: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub ok: bool,
    pub millis: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Unix time in milliseconds when `ok` last changed. The first result counts.
    pub last_state_transition_epoch_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyRequirement {
    All,
    Partial,
    /// Ready immediately. Probe results are not consulted.
    Any,
}

impl ReadyRequirement {
    pub fn as_str(self) -> &'static str {
        match self {
            ReadyRequirement::All => "all",
            ReadyRequirement::Partial => "partial",
            ReadyRequirement::Any => "any",
        }
    }
}

/// `None` requires every probe. `all`, `partial`, and `any` are the deployment values.
/// `any` does not wait for probes.
pub fn ready_requirement(value: Option<&str>) -> Result<ReadyRequirement, String> {
    match value.map(str::trim) {
        None => Ok(ReadyRequirement::All),
        Some("all") => Ok(ReadyRequirement::All),
        Some("partial") => Ok(ReadyRequirement::Partial),
        Some("any") => Ok(ReadyRequirement::Any),
        Some(other) => Err(format!(
            "EGRESS_READY {other:?} must be \"all\", \"partial\", or \"any\""
        )),
    }
}

pub fn is_ready(requirement: ReadyRequirement, egress_status: &str) -> bool {
    match requirement {
        ReadyRequirement::All => egress_status == "all",
        ReadyRequirement::Partial => egress_status == "all" || egress_status == "partial",
        ReadyRequirement::Any => true,
    }
}

/// Latest finished report, or an `unchecked` report when probes have not finished.
/// Does not start a probe and does not wait.
pub fn current_report() -> Report {
    let cached = lock().report.clone();
    match cached {
        Some(report) => stamp(report),
        None => Report {
            status: "unchecked",
            ok: 0,
            total: 0,
            probes: Vec::new(),
            last_probe_age_ms: 0,
            first_probe_startup_ms: 0,
            last_probe_epoch_s: 0,
            error: None,
        },
    }
}

#[derive(Clone, serde::Serialize)]
pub struct Report {
    pub status: &'static str,
    pub ok: usize,
    pub total: usize,
    pub probes: Vec<Probe>,
    /// Milliseconds from the last probe finishing until this report was served.
    pub last_probe_age_ms: u64,
    /// Milliseconds from process start until the first probe started.
    pub first_probe_startup_ms: u64,
    /// Unix time, in whole seconds, when the last probe finished.
    pub last_probe_epoch_s: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Built-in probes used when the deployment does not set `EGRESS_TARGETS`.
const DEFAULT_TARGETS: &str = "\
udp://1.1.1.1:53;\
tcp://9.9.9.9:443;\
udp://208.67.222.222:53;\
http://104.16.132.229:80/generate_204?host=cp.cloudflare.com&expect=204";

fn default_targets() -> Vec<Target> {
    parse_targets(DEFAULT_TARGETS).expect("built-in egress targets")
}

/// `None` uses the built-in probes. An empty string is an explicit empty list.
fn targets_from_env(value: Option<&str>) -> Result<Vec<Target>, String> {
    match value {
        None => Ok(default_targets()),
        Some(value) if value.trim().is_empty() => Ok(Vec::new()),
        Some(value) => parse_targets(value),
    }
}

fn parse_targets(spec: &str) -> Result<Vec<Target>, String> {
    let mut targets = Vec::new();
    for raw in spec.split(';') {
        let item = raw.trim();
        if item.is_empty() {
            continue;
        }
        targets.push(parse_target(item)?);
    }
    Ok(targets)
}

fn parse_target(item: &str) -> Result<Target, String> {
    let Some((scheme, rest)) = item.split_once("://") else {
        return Err(format!("egress target {item:?} needs a scheme://host:port"));
    };
    if rest.is_empty() {
        return Err(format!("egress target {item:?} is missing a host"));
    }
    match scheme {
        "udp" => {
            let (ip, port) = split_host_port(rest, item)?;
            Ok(Target {
                ip,
                port,
                proto: Proto::Udp,
            })
        }
        "tcp" => {
            let (ip, port) = split_host_port(rest, item)?;
            Ok(Target {
                ip,
                port,
                proto: Proto::Tcp,
            })
        }
        "http" => parse_http_target(rest, item),
        _ => Err(format!(
            "egress target {item:?} uses unsupported scheme {scheme:?}; use udp, tcp, or http"
        )),
    }
}

fn parse_http_target(rest: &str, item: &str) -> Result<Target, String> {
    let (address, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host_port, path) = match address.split_once('/') {
        Some((host_port, path)) => (host_port, format!("/{path}")),
        None => (address, "/".to_string()),
    };
    let (ip, port) = split_host_port(host_port, item)?;
    let mut host = None;
    let mut allowed = Vec::new();
    if !query.is_empty() {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let Some((key, value)) = pair.split_once('=') else {
                return Err(format!("egress target {item:?} has a bad query {pair:?}"));
            };
            match key {
                "host" if !value.is_empty() => host = Some(value.to_string()),
                "host" => return Err(format!("egress target {item:?} has an empty host")),
                "expect" => {
                    let code = value.parse::<u16>().map_err(|_| {
                        format!("egress target {item:?} has a bad expect status {value:?}")
                    })?;
                    allowed.push(code);
                }
                _ => {
                    return Err(format!(
                        "egress target {item:?} has unknown query key {key:?}"
                    ))
                }
            }
        }
    }
    let host = host.unwrap_or_else(|| ip.clone());
    Ok(Target {
        ip,
        port,
        proto: Proto::Http {
            host,
            path,
            allowed,
        },
    })
}

fn split_host_port(host_port: &str, item: &str) -> Result<(String, u16), String> {
    let Some((host, port_text)) = host_port.rsplit_once(':') else {
        return Err(format!("egress target {item:?} needs host:port"));
    };
    if host.is_empty() {
        return Err(format!("egress target {item:?} is missing a host"));
    }
    let port = port_text
        .parse::<u16>()
        .map_err(|_| format!("egress target {item:?} has a bad port {port_text:?}"))?;
    if port == 0 {
        return Err(format!(
            "egress target {item:?} has a bad port {port_text:?}"
        ));
    }
    Ok((host.to_string(), port))
}

struct Cache {
    fetched_at: Option<Instant>,
    refreshing: bool,
    report: Option<Report>,
    first_probe_at: Option<Instant>,
    last_probe_at: Option<Instant>,
    last_probe_epoch_s: u64,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    fetched_at: None,
    refreshing: false,
    report: None,
    first_probe_at: None,
    last_probe_at: None,
    last_probe_epoch_s: 0,
});
static NOTIFY: Notify = Notify::const_new();
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Remember when this process started. Call this at the beginning of `main`.
pub fn note_process_start() {
    let _ = PROCESS_START.set(Instant::now());
}

fn process_start() -> Instant {
    *PROCESS_START.get_or_init(Instant::now)
}

/// Spawn the first probe. Do not call this from the consume worker.
pub fn start() {
    let _ = process_start();
    tokio::spawn(async {
        cached_report().await;
    });
}

fn unix_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn unix_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn same_target(left: &Probe, right: &Probe) -> bool {
    left.proto == right.proto
        && left.ip == right.ip
        && left.port == right.port
        && left.host == right.host
        && left.path == right.path
}

/// Keep the previous transition time while `ok` stays the same.
fn apply_transitions(previous: &[Probe], probes: &mut [Probe]) {
    for probe in probes {
        if let Some(old) = previous.iter().find(|old| same_target(old, probe)) {
            if old.ok == probe.ok {
                probe.last_state_transition_epoch_ms = old.last_state_transition_epoch_ms;
            }
        }
    }
}

/// Age is measured at `now`. The first-probe offset and the epoch stay fixed.
fn timestamp_fields(
    process_start: Instant,
    first_probe_at: Instant,
    last_probe_at: Instant,
    now: Instant,
    last_probe_epoch_s: u64,
) -> (u64, u64, u64) {
    let last_probe_age_ms = now.saturating_duration_since(last_probe_at).as_millis() as u64;
    let first_probe_startup_ms = first_probe_at
        .saturating_duration_since(process_start)
        .as_millis() as u64;
    (
        last_probe_age_ms,
        first_probe_startup_ms,
        last_probe_epoch_s,
    )
}

fn stamp(mut report: Report) -> Report {
    let cache = lock();
    let started = process_start();
    let now = Instant::now();
    let (age_ms, startup_ms, epoch_s) = timestamp_fields(
        started,
        cache.first_probe_at.unwrap_or(started),
        cache.last_probe_at.unwrap_or(now),
        now,
        cache.last_probe_epoch_s,
    );
    drop(cache);
    report.last_probe_age_ms = age_ms;
    report.first_probe_startup_ms = startup_ms;
    report.last_probe_epoch_s = epoch_s;
    report
}

fn lock() -> std::sync::MutexGuard<'static, Cache> {
    CACHE.lock().unwrap_or_else(|err| err.into_inner())
}

#[derive(Debug, PartialEq, Eq)]
enum Choice {
    Serve,
    Wait,
    Refresh,
}

fn refresh_due(age: Option<Duration>, refresh: Duration) -> bool {
    match age {
        None => true,
        Some(age) => age >= refresh,
    }
}

/// A stored report is served until it is a minute old. A refresh already in
/// flight is not started again. The minute is claimed before the probes run,
/// including when they fail. `force` starts a probe even when the report is fresh.
fn cache_choice(has_report: bool, age: Option<Duration>, refreshing: bool, force: bool) -> Choice {
    if force {
        if refreshing {
            Choice::Wait
        } else {
            Choice::Refresh
        }
    } else if has_report && !refresh_due(age, REFRESH) {
        Choice::Serve
    } else if refreshing {
        Choice::Wait
    } else {
        Choice::Refresh
    }
}

enum Step {
    Serve(Report),
    Wait,
    Refresh,
}

/// Return the cached probe report, refreshing it at most once a minute.
pub async fn cached_report() -> Report {
    load_report(false).await
}

/// Probe now, even when the cached report is younger than a minute.
/// A probe already in flight is reused instead of starting a second one.
pub async fn forced_report() -> Report {
    load_report(true).await
}

async fn load_report(mut force: bool) -> Report {
    let _ = process_start();
    loop {
        let notified = NOTIFY.notified();
        let step = {
            let mut cache = lock();
            let age = cache.fetched_at.map(|at| at.elapsed());
            match cache_choice(cache.report.is_some(), age, cache.refreshing, force) {
                Choice::Serve => Step::Serve(cache.report.clone().unwrap()),
                Choice::Wait => Step::Wait,
                Choice::Refresh => {
                    cache.refreshing = true;
                    cache.fetched_at = Some(Instant::now());
                    if cache.first_probe_at.is_none() {
                        cache.first_probe_at = Some(Instant::now());
                    }
                    Step::Refresh
                }
            }
        };
        match step {
            Step::Serve(report) => return stamp(report),
            Step::Wait => {
                notified.await;
                // The probe that was already running satisfies this request.
                force = false;
            }
            Step::Refresh => {
                struct ClearRefresh;
                impl Drop for ClearRefresh {
                    fn drop(&mut self) {
                        lock().refreshing = false;
                        NOTIFY.notify_waiters();
                    }
                }
                let _clear = ClearRefresh;
                let mut report = probe().await;
                {
                    let mut cache = lock();
                    let previous = cache
                        .report
                        .as_ref()
                        .map(|old| old.probes.as_slice())
                        .unwrap_or(&[]);
                    apply_transitions(previous, &mut report.probes);
                    cache.last_probe_at = Some(Instant::now());
                    cache.last_probe_epoch_s = unix_epoch_secs();
                    cache.report = Some(report.clone());
                }
                return stamp(report);
            }
        }
    }
}

fn status(ok: usize, total: usize) -> &'static str {
    if total == 0 || ok == 0 {
        "failed"
    } else if ok == total {
        "all"
    } else {
        "partial"
    }
}

fn probe_labels(target: &Target) -> (&'static str, Option<String>, Option<String>) {
    match &target.proto {
        Proto::Udp => ("UDP", None, None),
        Proto::Tcp => ("TCP", None, None),
        Proto::Http { host, path, .. } => ("HTTP", Some(host.clone()), Some(path.clone())),
    }
}

fn missed_probe(target: &Target, millis: f64) -> Probe {
    let (proto, host, path) = probe_labels(target);
    Probe {
        proto,
        ip: target.ip.clone(),
        port: target.port,
        host,
        path,
        ok: false,
        millis,
        bytes: None,
        last_state_transition_epoch_ms: unix_epoch_ms(),
    }
}

async fn try_tcp(
    ip: &str,
    port: u16,
    is_http: bool,
    host: Option<&str>,
    path: &str,
    allowed: Option<&[u16]>,
) -> bool {
    let addr = format!("{ip}:{port}");
    let Ok(Ok(mut stream)) = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::net::TcpStream::connect(&addr),
    )
    .await
    else {
        return false;
    };
    if !is_http {
        return true;
    }
    let host_hdr = host.unwrap_or(ip);
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).await.is_err() {
        return false;
    }
    let mut buf = [0u8; 128];
    let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(400), stream.read(&mut buf)).await
    else {
        return false;
    };
    if n == 0 {
        return false;
    }
    let line = std::str::from_utf8(&buf[..n]).unwrap_or("");
    let status_line = line.lines().next().unwrap_or("");
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return false;
    }
    let Ok(code) = code_str.parse::<u16>() else {
        return false;
    };
    match allowed {
        Some(allowed) => allowed.contains(&code),
        None => (200..400).contains(&code),
    }
}

async fn try_udp(ip: &str, port: u16) -> (bool, Option<u64>) {
    let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else {
        return (false, None);
    };
    if sock.connect(format!("{ip}:{port}")).await.is_err() {
        return (false, None);
    }
    if sock.send(DNS_QUERY).await.is_err() {
        return (false, None);
    }
    let mut buf = [0u8; 512];
    match tokio::time::timeout(Duration::from_millis(800), sock.recv(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => (true, Some(n as u64)),
        _ => (false, None),
    }
}

async fn probe_one(target: Target) -> Probe {
    let started = Instant::now();
    let (ok, bytes, proto, host, path) = match &target.proto {
        Proto::Udp => {
            let (ok, bytes) = try_udp(&target.ip, target.port).await;
            (ok, bytes, "UDP", None, None)
        }
        Proto::Tcp => {
            let ok = try_tcp(&target.ip, target.port, false, None, "/", None).await;
            (ok, None, "TCP", None, None)
        }
        Proto::Http {
            host,
            path,
            allowed,
        } => {
            let allowed = if allowed.is_empty() {
                None
            } else {
                Some(allowed.as_slice())
            };
            let ok = try_tcp(
                &target.ip,
                target.port,
                true,
                Some(host.as_str()),
                path.as_str(),
                allowed,
            )
            .await;
            (ok, None, "HTTP", Some(host.clone()), Some(path.clone()))
        }
    };
    let millis = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
    Probe {
        proto,
        ip: target.ip,
        port: target.port,
        host,
        path,
        ok,
        millis,
        bytes,
        last_state_transition_epoch_ms: unix_epoch_ms(),
    }
}

async fn probe() -> Report {
    let targets = match targets_from_env(std::env::var("EGRESS_TARGETS").ok().as_deref()) {
        Ok(targets) => targets,
        Err(err) => {
            println!("egress: {err}");
            let _ = io::stdout().flush();
            return Report {
                status: "failed",
                ok: 0,
                total: 0,
                probes: Vec::new(),
                last_probe_age_ms: 0,
                first_probe_startup_ms: 0,
                last_probe_epoch_s: 0,
                error: Some(err),
            };
        }
    };
    let total = targets.len();
    let mut set = tokio::task::JoinSet::new();
    for (index, target) in targets.iter().cloned().enumerate() {
        set.spawn(async move { (index, probe_one(target).await) });
    }
    let mut slots = vec![None; total];
    let deadline = tokio::time::Instant::now() + BUDGET;
    loop {
        if slots.iter().all(|slot| slot.is_some()) {
            break;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, set.join_next()).await {
            Ok(Some(Ok((index, probe)))) => slots[index] = Some(probe),
            _ => break,
        }
    }
    drop(set);
    let probes: Vec<Probe> = slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| slot.unwrap_or_else(|| missed_probe(&targets[index], 2000.0)))
        .collect();
    let ok = probes.iter().filter(|probe| probe.ok).count();
    let status = status(ok, total);
    println!("egress: {status} {ok}/{total}");
    let _ = io::stdout().flush();
    Report {
        status,
        ok,
        total,
        probes,
        last_probe_age_ms: 0,
        first_probe_startup_ms: 0,
        last_probe_epoch_s: 0,
        error: None,
    }
}

pub fn format_report(report: &Report) -> String {
    let mut out = format!(
        "=== egress ===\nstatus: {}\nok: {}/{}\n",
        report.status, report.ok, report.total
    );
    if let Some(error) = &report.error {
        out.push_str(&format!("error: {error}\n"));
    }
    out.push_str(&format!(
        "last probe: {}ms ago\nfirst probe: {}ms after start\nlast probe epoch: {}\n",
        report.last_probe_age_ms, report.first_probe_startup_ms, report.last_probe_epoch_s
    ));
    for probe in &report.probes {
        let mark = if probe.ok { "ok" } else { "failed" };
        let target = match (probe.host.as_deref(), probe.path.as_deref()) {
            (Some(host), Some(path)) => format!("{host}{path} "),
            _ => String::new(),
        };
        let bytes = probe
            .bytes
            .map(|n| format!(" {n} bytes"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{} {}:{} {target}{mark} {:.1}ms{bytes} transition {}\n",
            probe.proto, probe.ip, probe.port, probe.millis, probe.last_state_transition_epoch_ms
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{cache_choice, status, Choice};

    #[test]
    fn cache_serves_for_one_minute() {
        let fresh = Some(std::time::Duration::from_secs(59));
        let due = Some(std::time::Duration::from_secs(60));
        assert_eq!(cache_choice(false, None, false, false), Choice::Refresh);
        assert_eq!(cache_choice(false, None, true, false), Choice::Wait);
        assert_eq!(cache_choice(true, fresh, false, false), Choice::Serve);
        assert_eq!(cache_choice(true, fresh, true, false), Choice::Serve);
        assert_eq!(cache_choice(true, due, false, false), Choice::Refresh);
        assert_eq!(cache_choice(true, due, true, false), Choice::Wait);
        assert_eq!(cache_choice(true, fresh, false, true), Choice::Refresh);
        assert_eq!(cache_choice(true, fresh, true, true), Choice::Wait);
        assert_eq!(cache_choice(false, None, false, true), Choice::Refresh);
    }

    #[test]
    fn timestamps_are_age_startup_offset_and_epoch() {
        let start = std::time::Instant::now();
        let first = start + std::time::Duration::from_millis(5);
        let last = start + std::time::Duration::from_millis(1000);
        let now = start + std::time::Duration::from_millis(1500);
        let (age_ms, startup_ms, epoch_s) =
            super::timestamp_fields(start, first, last, now, 1_700_000_000);
        assert_eq!(age_ms, 500);
        assert_eq!(startup_ms, 5);
        assert_eq!(epoch_s, 1_700_000_000);
    }

    fn sample(
        proto: &'static str,
        ip: &str,
        path: Option<&str>,
        ok: bool,
        transition: u64,
    ) -> super::Probe {
        super::Probe {
            proto,
            ip: ip.to_string(),
            port: 53,
            host: path.map(|_| "example.test".to_string()),
            path: path.map(str::to_string),
            ok,
            millis: 1.0,
            bytes: None,
            last_state_transition_epoch_ms: transition,
        }
    }

    #[test]
    fn transition_epoch_moves_only_when_ok_changes() {
        let previous = vec![
            sample("UDP", "1.1.1.1", None, true, 1_000),
            sample("TCP", "9.9.9.9", None, false, 2_000),
            sample("HTTP", "104.16.132.229", Some("/a"), true, 3_000),
        ];
        let mut next = vec![
            sample("UDP", "1.1.1.1", None, true, 5_000),
            sample("TCP", "9.9.9.9", None, true, 6_000),
            sample("HTTP", "104.16.132.229", Some("/a"), false, 7_000),
            sample("HTTP", "104.16.132.229", Some("/b"), true, 8_000),
        ];
        super::apply_transitions(&previous, &mut next);
        assert_eq!(next[0].last_state_transition_epoch_ms, 1_000);
        assert_eq!(next[1].last_state_transition_epoch_ms, 6_000);
        assert_eq!(next[2].last_state_transition_epoch_ms, 7_000);
        assert_eq!(next[3].last_state_transition_epoch_ms, 8_000);
    }

    #[test]
    fn status_is_all_partial_or_failed() {
        assert_eq!(status(4, 4), "all");
        assert_eq!(status(1, 4), "partial");
        assert_eq!(status(0, 4), "failed");
        assert_eq!(status(0, 0), "failed");
    }

    #[test]
    fn unset_env_uses_the_built_in_targets() {
        let targets = super::targets_from_env(None).unwrap();
        assert_eq!(targets.len(), 4);
        assert_eq!(targets[0].ip, "1.1.1.1");
        assert_eq!(targets[0].port, 53);
        assert!(matches!(targets[0].proto, super::Proto::Udp));
        assert!(matches!(targets[1].proto, super::Proto::Tcp));
        match &targets[3].proto {
            super::Proto::Http {
                host,
                path,
                allowed,
            } => {
                assert_eq!(host, "cp.cloudflare.com");
                assert_eq!(path, "/generate_204");
                assert_eq!(allowed, &vec![204]);
            }
            _ => panic!("last built-in target should be http"),
        }
    }

    #[test]
    fn targets_parse_from_the_deployment_list() {
        let targets = super::parse_targets(
            " tcp://10.0.0.8:443 ; udp://10.1.0.1:53 ; http://10.2.0.5:8080/health?host=probe.internal&expect=200&expect=204 ",
        )
        .unwrap();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].ip, "10.0.0.8");
        assert_eq!(targets[0].port, 443);
        assert!(matches!(targets[1].proto, super::Proto::Udp));
        match &targets[2].proto {
            super::Proto::Http {
                host,
                path,
                allowed,
            } => {
                assert_eq!(host, "probe.internal");
                assert_eq!(path, "/health");
                assert_eq!(allowed, &vec![200, 204]);
            }
            _ => panic!("expected http"),
        }
        assert!(super::targets_from_env(Some("")).unwrap().is_empty());
        assert!(super::targets_from_env(Some("   ")).unwrap().is_empty());
        assert!(super::parse_targets("https://10.0.0.1:443").is_err());
        assert!(super::parse_targets("tcp://10.0.0.1").is_err());
        assert!(super::parse_targets("udp://10.0.0.1:53;nope").is_err());
    }

    #[test]
    fn readiness_follows_all_partial_or_any() {
        use super::ReadyRequirement::{All, Any, Partial};
        assert_eq!(super::ready_requirement(None).unwrap(), All);
        assert_eq!(super::ready_requirement(Some("all")).unwrap(), All);
        assert_eq!(
            super::ready_requirement(Some(" partial ")).unwrap(),
            Partial
        );
        assert_eq!(super::ready_requirement(Some("any")).unwrap(), Any);
        assert_eq!(super::ready_requirement(Some(" any ")).unwrap(), Any);
        assert_eq!(Any.as_str(), "any");
        assert!(super::ready_requirement(Some("")).is_err());
        assert!(super::ready_requirement(Some("sometimes")).is_err());
        let err = super::ready_requirement(Some("nope")).unwrap_err();
        assert!(err.contains("any"), "{err}");
        assert!(super::is_ready(All, "all"));
        assert!(!super::is_ready(All, "partial"));
        assert!(!super::is_ready(All, "failed"));
        assert!(super::is_ready(Partial, "all"));
        assert!(super::is_ready(Partial, "partial"));
        assert!(!super::is_ready(Partial, "failed"));
        assert!(super::is_ready(Any, "all"));
        assert!(super::is_ready(Any, "partial"));
        assert!(super::is_ready(Any, "failed"));
        assert!(super::is_ready(Any, "unchecked"));
    }

    #[test]
    fn current_report_does_not_start_probes() {
        let report = super::current_report();
        assert_eq!(report.status, "unchecked");
        assert!(report.probes.is_empty());
        assert_eq!(report.ok, 0);
        assert_eq!(report.total, 0);
        let cache = super::lock();
        assert!(!cache.refreshing);
        assert!(cache.report.is_none());
        assert!(cache.fetched_at.is_none());
    }
}
