use axum::extract::{Query, RawQuery};
use axum::http::{header, HeaderMap};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use futures::stream::{Stream};
use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::sleep;

static PROCESS_START: OnceLock<Instant> = OnceLock::new();
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);

fn note_process_start() {
    let _ = PROCESS_START.set(Instant::now());
}

fn process_uptime_secs() -> f64 {
    PROCESS_START
        .get()
        .map(|start| start.elapsed().as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(serde::Deserialize)]
struct ConsumeParams {
    mb: Option<usize>,
    hold: Option<u64>,
    block: Option<usize>,
    rate: Option<f64>,
    proc: Option<u8>,
}

fn read_file(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("(failed: {e})\n"))
}

fn read_file_trim(path: &str) -> String {
    read_file(path).trim().to_string()
}

fn free_like() -> String {
    let mem = read_file("/proc/meminfo");
    let mut total = 0u64;
    let mut free = 0u64;
    let mut available = 0u64;
    let mut buffers = 0u64;
    let mut cached = 0u64;
    for line in mem.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            let val = parts[1].parse::<u64>().unwrap_or(0);
            match parts[0] {
                "MemTotal:" => total = val,
                "MemFree:" => free = val,
                "MemAvailable:" => available = val,
                "Buffers:" => buffers = val,
                "Cached:" => cached = val,
                _ => {}
            }
        }
    }
    let used = total.saturating_sub(free).saturating_sub(buffers).saturating_sub(cached);
    format!(
        "              total        used        free      shared  buff/cache   available\n\
         Mem:    {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}\n",
        total / 1024,
        used / 1024,
        free / 1024,
        0,
        (buffers + cached) / 1024,
        available / 1024
    )
}

fn meminfo_excerpt() -> String {
    let mem = read_file("/proc/meminfo");
    let keys = [
        "MemTotal:", "MemFree:", "MemAvailable:", "Buffers:", "Cached:",
        "SwapTotal:", "SwapFree:", "Slab:", "KernelStack:", "PageTables:",
    ];
    mem.lines()
        .filter(|l| keys.iter().any(|k| l.starts_with(k)))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

struct ProcessMem {
    pid: String,
    name: String,
    rss_kib: u64,
    vsz_kib: u64,
    anon_kib: u64,
    file_kib: u64,
    shmem_kib: u64,
}

fn process_records() -> Vec<ProcessMem> {
    let mut entries = Vec::new();
    if let Ok(dir) = fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let pid = entry.file_name().to_string_lossy().to_string();
            if !pid.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let status = match fs::read_to_string(format!("/proc/{pid}/status")) {
                Ok(status) => status,
                Err(_) => continue,
            };
            let mut name = String::new();
            let mut rss_kib = 0u64;
            let mut vsz_kib = 0u64;
            let mut anon_kib = 0u64;
            let mut file_kib = 0u64;
            let mut shmem_kib = 0u64;
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Name:") {
                    name = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("VmRSS:") {
                    rss_kib = rest.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("VmSize:") {
                    vsz_kib = rest.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssAnon:") {
                    anon_kib = rest.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssFile:") {
                    file_kib = rest.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssShmem:") {
                    shmem_kib = rest.split_whitespace().next().unwrap_or("0").parse().unwrap_or(0);
                }
            }
            entries.push(ProcessMem {
                pid,
                name,
                rss_kib,
                vsz_kib,
                anon_kib,
                file_kib,
                shmem_kib,
            });
        }
    }
    entries.sort_by(|a, b| b.rss_kib.cmp(&a.rss_kib));
    entries
}

fn process_memory() -> String {
    process_records()
        .iter()
        .map(|proc| {
            format!(
                "pid={:<6} rss={:<8} kB  vsz={:<8} kB  anon={:<8} file={:<8} shmem={:<8}  {}",
                proc.pid,
                proc.rss_kib,
                proc.vsz_kib,
                proc.anon_kib,
                proc.file_kib,
                proc.shmem_kib,
                proc.name
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

fn push_unique(dirs: &mut Vec<String>, path: &str) {
    if !dirs.iter().any(|existing| existing == path) {
        dirs.push(path.to_string());
    }
}

fn cpu_candidate_dirs(cgroup_text: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    for line in cgroup_text.lines() {
        let mut parts = line.splitn(3, ':');
        let _id = parts.next();
        let Some(controllers) = parts.next() else {
            continue;
        };
        let rel = parts.next().unwrap_or("").trim_start_matches('/');
        if controllers.is_empty() {
            if !rel.is_empty() {
                push_unique(&mut dirs, &format!("/sys/fs/cgroup/{rel}"));
            }
            push_unique(&mut dirs, "/sys/fs/cgroup");
            continue;
        }
        let names: Vec<&str> = controllers.split(',').filter(|name| !name.is_empty()).collect();
        if !names.iter().any(|name| *name == "cpu" || *name == "cpuacct" || *name == "cpuset") {
            continue;
        }
        let mut mounts = vec![controllers.to_string()];
        for name in names {
            if !mounts.iter().any(|mount| mount == name) {
                mounts.push(name.to_string());
            }
        }
        for mount in mounts {
            if !rel.is_empty() {
                push_unique(&mut dirs, &format!("/sys/fs/cgroup/{mount}/{rel}"));
            }
            push_unique(&mut dirs, &format!("/sys/fs/cgroup/{mount}"));
        }
    }
    for extra in [
        "/sys/fs/cgroup",
        "/sys/fs/cgroup/cpu",
        "/sys/fs/cgroup/cpuacct",
        "/sys/fs/cgroup/cpu,cpuacct",
        "/sys/fs/cgroup/cpuset",
    ] {
        push_unique(&mut dirs, extra);
    }
    dirs
}

fn quota_from_cpu_max(text: &str) -> Option<String> {
    let mut parts = text.split_whitespace();
    let quota = parts.next()?;
    let period = parts.next()?;
    if quota == "max" {
        return Some("max".to_string());
    }
    let quota: f64 = quota.parse().ok()?;
    let period: f64 = period.parse().ok()?;
    if period <= 0.0 {
        return None;
    }
    Some(format!("{:.3} cpu", quota / period))
}

fn quota_from_cfs(quota_text: &str, period_text: &str) -> Option<String> {
    let quota: i64 = quota_text.trim().parse().ok()?;
    let period: i64 = period_text.trim().parse().ok()?;
    if quota < 0 || period <= 0 {
        return Some("max".to_string());
    }
    Some(format!("{:.3} cpu", quota as f64 / period as f64))
}

fn find_cpu_quota(dirs: &[String]) -> Option<(String, String)> {
    for dir in dirs {
        let path = format!("{dir}/cpu.max");
        if let Ok(text) = fs::read_to_string(&path) {
            if let Some(quota) = quota_from_cpu_max(&text) {
                return Some((quota, path));
            }
        }
    }
    for dir in dirs {
        let quota_path = format!("{dir}/cpu.cfs_quota_us");
        let period_path = format!("{dir}/cpu.cfs_period_us");
        let Ok(quota_text) = fs::read_to_string(&quota_path) else {
            continue;
        };
        let Ok(period_text) = fs::read_to_string(&period_path) else {
            continue;
        };
        if let Some(quota) = quota_from_cfs(&quota_text, &period_text) {
            return Some((quota, format!("{quota_path} / {period_path}")));
        }
    }
    None
}

fn describe_cpu_quota(dirs: &[String]) -> String {
    match find_cpu_quota(dirs) {
        Some((quota, source)) => format!("quota: {quota} ({source})\n"),
        None => "quota: (failed)\n".to_string(),
    }
}

fn push_cgroup_cpu_file(out: &mut String, filename: &str, dirs: &[String]) {
    let mut seen: Vec<(String, String)> = Vec::new();
    for dir in dirs {
        let path = format!("{dir}/{filename}");
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let mut text = text.trim().to_string();
        if text.chars().count() > 240 {
            text.truncate(240);
            text.push_str("...");
        }
        if filename == "cpuacct.usage" {
            if let Ok(ns) = text.parse::<u64>() {
                text = format!("{text} ({:.3}s)", ns as f64 / 1_000_000_000.0);
            }
        }
        if seen.iter().any(|(_, previous)| previous == &text) {
            continue;
        }
        seen.push((path, text));
    }
    if seen.is_empty() {
        out.push_str(filename);
        out.push_str(": (failed)\n");
        return;
    }
    for (path, text) in seen {
        if text.contains('\n') {
            out.push_str("--- ");
            out.push_str(filename);
            out.push_str(" (");
            out.push_str(&path);
            out.push_str(") ---\n");
            out.push_str(&text);
            out.push('\n');
        } else {
            out.push_str(filename);
            out.push_str(": ");
            out.push_str(&text);
            out.push_str(" (");
            out.push_str(&path);
            out.push_str(")\n");
        }
    }
}

fn cgroup_cpu_report() -> String {
    let cgroup_text = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let dirs = cpu_candidate_dirs(&cgroup_text);
    let mut b = String::new();
    b.push_str("=== cgroup cpu ===\n");
    b.push_str(&describe_cpu_quota(&dirs));
    for filename in [
        "cpu.max",
        "cpu.weight",
        "cpu.max.burst",
        "cpu.stat",
        "cpu.pressure",
        "cpu.cfs_quota_us",
        "cpu.cfs_period_us",
        "cpu.shares",
        "cpuacct.usage",
        "cpuacct.usage_percpu",
        "cpuacct.stat",
        "cpuset.cpus",
        "cpuset.cpus.effective",
        "cpuset.effective_cpus",
    ] {
        push_cgroup_cpu_file(&mut b, filename, &dirs);
    }
    b
}

fn cgroup_report() -> String {
    let mut b = String::new();
    b.push_str("=== cgroup path ===\n");
    b.push_str(&read_file("/proc/self/cgroup"));

    b.push_str("=== cgroup memory (v2-style) ===\n");
    b.push_str("memory.current: ");
    b.push_str(&read_file_trim("/sys/fs/cgroup/memory.current"));
    b.push('\n');
    b.push_str("memory.max: ");
    b.push_str(&read_file_trim("/sys/fs/cgroup/memory.max"));
    b.push('\n');
    b.push_str("--- memory.stat (key fields) ---\n");
    let stat = read_file("/sys/fs/cgroup/memory.stat");
    for line in stat.lines() {
        if ["anon ", "file ", "slab ", "kernel ", "kernel_stack ", "sock ", "pagetables ", "shmem "]
            .iter()
            .any(|p| line.starts_with(p))
        {
            b.push_str(line);
            b.push('\n');
        }
    }

    b.push_str("=== cgroup memory (v1-style) ===\n");
    b.push_str("usage_in_bytes: ");
    b.push_str(&read_file_trim("/sys/fs/cgroup/memory/memory.usage_in_bytes"));
    b.push('\n');
    b.push_str("limit_in_bytes: ");
    b.push_str(&read_file_trim("/sys/fs/cgroup/memory/memory.limit_in_bytes"));
    b.push('\n');
    b.push_str("--- memory.stat (key fields) ---\n");
    let stat1 = read_file("/sys/fs/cgroup/memory/memory.stat");
    for line in stat1.lines() {
        if ["rss ", "cache ", "mapped_file ", "shmem ", "kernel ", "slab "]
            .iter()
            .any(|p| line.starts_with(p))
        {
            b.push_str(line);
            b.push('\n');
        }
    }
    b.push_str(&cgroup_cpu_report());
    b
}

fn env_check() -> String {
    let mut b = String::new();
    b.push_str("--- DMI product_name (official Gen2 marker) ---\n");
    match fs::read_to_string("/sys/class/dmi/id/product_name") {
        Ok(s) => {
            let product = s.trim();
            b.push_str(&format!("product_name: {product}\n"));
            if product == "Google Compute Engine" {
                b.push_str("looks_like_gen2: yes\n");
            } else {
                b.push_str("looks_like_gen2: no (or unexpected value)\n");
            }
        }
        Err(e) => b.push_str(&format!("product_name: missing ({e}) — typical of Gen1/gVisor\n")),
    }

    b.push_str("\n--- other DMI fields ---\n");
    if let Ok(dir) = fs::read_dir("/sys/class/dmi/id") {
        for entry in dir.flatten() {
            if entry.path().is_file() {
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    b.push_str(&format!(
                        "{}: {}\n",
                        entry.file_name().to_string_lossy(),
                        content.trim()
                    ));
                }
            }
        }
    } else {
        b.push_str("no dmi dir\n");
    }

    b.push_str("\n--- kernel / boot ---\n");
    b.push_str(&read_file("/proc/version"));
    b.push_str("cmdline: ");
    b.push_str(&read_file_trim("/proc/cmdline"));
    b.push('\n');

    b.push_str("\n--- /proc/1/cmdline (init check) ---\n");
    if let Ok(mut f) = fs::File::open("/proc/1/cmdline") {
        let mut buf = Vec::new();
        let _ = f.read_to_end(&mut buf);
        b.push_str(&String::from_utf8_lossy(&buf).replace('\0', " "));
        b.push('\n');
    } else {
        b.push_str("n/a\n");
    }

    b.push_str("\n--- /proc/self/status (Pid / PPid) ---\n");
    let status = read_file("/proc/self/status");
    for line in status.lines() {
        if line.starts_with("Pid:") || line.starts_with("PPid:") || line.starts_with("Name:") {
            b.push_str(line);
            b.push('\n');
        }
    }

    b.push_str("\n--- CPU / hypervisor flags ---\n");
    let cpu = read_file("/proc/cpuinfo");
    for line in cpu.lines() {
        if line.starts_with("processor")
            || line.starts_with("model name")
            || line.starts_with("flags")
            || line.starts_with("hypervisor")
        {
            b.push_str(line);
            b.push('\n');
        }
    }

    b.push_str("\n--- cgroup mount style ---\n");
    if let Ok(dir) = fs::read_dir("/sys/fs/cgroup") {
        let names: Vec<_> = dir
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .take(20)
            .collect();
        b.push_str(&names.join("\n"));
        b.push('\n');
    } else {
        b.push_str("n/a\n");
    }
    b
}

/// `starttime` in `/proc/pid/stat` is clock ticks since kernel boot.
/// Linux USER_HZ is 100 on x86_64, which is what Cloud Run runs.
const USER_HZ: f64 = 100.0;

fn start_ticks_from_stat(stat: &str) -> Option<u64> {
    let rest = stat.rfind(')')? + 1;
    let mut fields = stat[rest..].split_whitespace();
    // After "(comm)": state is field 3, starttime is field 22.
    fields.nth(19)?.parse().ok()
}

fn pid_etime_secs(pid: u32) -> Option<f64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = start_ticks_from_stat(&stat)?;
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    let kernel: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    let elapsed = kernel - (ticks as f64) / USER_HZ;
    (elapsed.is_finite() && elapsed >= 0.0).then_some(elapsed)
}

fn uptime_report() -> String {
    // Gen2's /proc/uptime is the microVM, not this container. This process is
    // the container entrypoint, so its own clock is the container uptime.
    let pid1 = match pid_etime_secs(1) {
        Some(secs) => format!("{secs:.2}s"),
        None => "(failed)".to_string(),
    };
    let kernel = read_file_trim("/proc/uptime");
    format!(
        "container: {:.2}s | pid1: {pid1} | kernel (/proc/uptime): {kernel}\n",
        process_uptime_secs()
    )
}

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
    stream.set_read_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(timeout)).map_err(|e| e.to_string())?;
    let req = format!(
        "GET {path} HTTP/1.0\r\n\
         Host: metadata.google.internal\r\n\
         Metadata-Flavor: Google\r\n\
         Connection: close\r\n\
         \r\n"
    );
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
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
    let agent = ureq::AgentBuilder::new()
        .timeout(IPINFO_TIMEOUT)
        .build();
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

fn refresh_ipinfo() {
    {
        let mut cache = ipinfo_lock();
        let age = cache.fetched_at.map(|at| at.elapsed());
        if !ipinfo_refresh_due(age, IPINFO_REFRESH) {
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

struct IfaceInfo {
    name: String,
    flags: u32,
    mac: Option<String>,
    mtu: Option<String>,
    operstate: Option<String>,
    rx_bytes: Option<String>,
    tx_bytes: Option<String>,
    addrs: Vec<String>,
}

fn iface_slot<'a>(ifaces: &'a mut Vec<IfaceInfo>, name: &str) -> &'a mut IfaceInfo {
    if let Some(index) = ifaces.iter().position(|iface| iface.name == name) {
        return &mut ifaces[index];
    }
    ifaces.push(IfaceInfo {
        name: name.to_string(),
        flags: 0,
        mac: None,
        mtu: None,
        operstate: None,
        rx_bytes: None,
        tx_bytes: None,
        addrs: Vec::new(),
    });
    ifaces.last_mut().expect("just pushed")
}

fn flag_names(flags: u32) -> String {
    let mut names = Vec::new();
    for (bit, name) in [
        (libc::IFF_UP, "up"),
        (libc::IFF_BROADCAST, "broadcast"),
        (libc::IFF_LOOPBACK, "loopback"),
        (libc::IFF_POINTOPOINT, "pointopoint"),
        (libc::IFF_RUNNING, "running"),
        (libc::IFF_MULTICAST, "multicast"),
    ] {
        if flags & (bit as u32) != 0 {
            names.push(name);
        }
    }
    if names.is_empty() {
        format!("{flags:#x}")
    } else {
        names.join(",")
    }
}

fn prefix_len(octets: &[u8]) -> u32 {
    octets.iter().map(|byte| byte.count_ones()).sum()
}

fn format_sockaddr(addr: *const libc::sockaddr, mask: *const libc::sockaddr) -> Option<String> {
    if addr.is_null() {
        return None;
    }
    let family = unsafe { (*addr).sa_family as i32 };
    if family == libc::AF_INET {
        let inet = unsafe { &*(addr as *const libc::sockaddr_in) };
        let ip = std::net::Ipv4Addr::from(u32::from_be(inet.sin_addr.s_addr));
        let prefix = if mask.is_null() {
            None
        } else if unsafe { (*mask).sa_family as i32 } == libc::AF_INET {
            let netmask = unsafe { &*(mask as *const libc::sockaddr_in) };
            Some(prefix_len(&u32::from_be(netmask.sin_addr.s_addr).to_be_bytes()))
        } else {
            None
        };
        return Some(match prefix {
            Some(bits) => format!("inet {ip}/{bits}"),
            None => format!("inet {ip}"),
        });
    }
    if family == libc::AF_INET6 {
        let inet6 = unsafe { &*(addr as *const libc::sockaddr_in6) };
        let ip = std::net::Ipv6Addr::from(inet6.sin6_addr.s6_addr);
        let prefix = if mask.is_null() {
            None
        } else if unsafe { (*mask).sa_family as i32 } == libc::AF_INET6 {
            let netmask = unsafe { &*(mask as *const libc::sockaddr_in6) };
            Some(prefix_len(&netmask.sin6_addr.s6_addr))
        } else {
            None
        };
        return Some(match prefix {
            Some(bits) => format!("inet6 {ip}/{bits}"),
            None => format!("inet6 {ip}"),
        });
    }
    #[cfg(target_os = "linux")]
    if family == libc::AF_PACKET {
        let link = unsafe { &*(addr as *const libc::sockaddr_ll) };
        let len = link.sll_halen as usize;
        if len > 0 && len <= link.sll_addr.len() {
            let mac = link.sll_addr[..len]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join(":");
            if mac != "00:00:00:00:00:00" {
                return Some(format!("mac {mac}"));
            }
        }
    }
    None
}

fn collect_ifaddrs(ifaces: &mut Vec<IfaceInfo>) -> Result<(), String> {
    struct Ifaddrs(*mut libc::ifaddrs);
    impl Drop for Ifaddrs {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    let mut head = std::ptr::null_mut();
    let rc = unsafe { libc::getifaddrs(&mut head) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let _guard = Ifaddrs(head);
    let mut cursor = head;
    while !cursor.is_null() {
        let ifa = unsafe { &*cursor };
        if !ifa.ifa_name.is_null() {
            let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
                .to_string_lossy()
                .into_owned();
            let flags = ifa.ifa_flags as u32;
            let iface = iface_slot(ifaces, &name);
            iface.flags |= flags;
            if let Some(formatted) = format_sockaddr(ifa.ifa_addr, ifa.ifa_netmask) {
                if let Some(mac) = formatted.strip_prefix("mac ") {
                    if iface.mac.is_none() {
                        iface.mac = Some(mac.to_string());
                    }
                } else if !iface.addrs.iter().any(|existing| existing == &formatted) {
                    iface.addrs.push(formatted);
                }
            }
        }
        cursor = ifa.ifa_next;
    }
    Ok(())
}

fn enrich_sysfs(ifaces: &mut Vec<IfaceInfo>) {
    let Ok(dir) = fs::read_dir("/sys/class/net") else {
        return;
    };
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let iface = iface_slot(ifaces, &name);
        let base = entry.path();
        if iface.mac.is_none() {
            if let Ok(mac) = fs::read_to_string(base.join("address")) {
                let mac = mac.trim();
                if !mac.is_empty() && mac != "00:00:00:00:00:00" {
                    iface.mac = Some(mac.to_string());
                }
            }
        }
        if let Ok(mtu) = fs::read_to_string(base.join("mtu")) {
            let mtu = mtu.trim();
            if !mtu.is_empty() {
                iface.mtu = Some(mtu.to_string());
            }
        }
        if let Ok(state) = fs::read_to_string(base.join("operstate")) {
            let state = state.trim();
            if !state.is_empty() {
                iface.operstate = Some(state.to_string());
            }
        }
    }
}

fn enrich_dev_stats(ifaces: &mut Vec<IfaceInfo>) {
    let Ok(text) = fs::read_to_string("/proc/net/dev") else {
        return;
    };
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let rx = fields.next();
        let tx = fields.nth(7);
        let iface = iface_slot(ifaces, name.trim());
        if let Some(rx) = rx {
            iface.rx_bytes = Some(rx.to_string());
        }
        if let Some(tx) = tx {
            iface.tx_bytes = Some(tx.to_string());
        }
    }
}

fn collect_interfaces() -> (Vec<IfaceInfo>, Option<String>) {
    let mut ifaces = Vec::new();
    let ifaddr_error = collect_ifaddrs(&mut ifaces).err();
    enrich_sysfs(&mut ifaces);
    enrich_dev_stats(&mut ifaces);
    (ifaces, ifaddr_error)
}

fn network_interfaces_report() -> String {
    let (ifaces, ifaddr_error) = collect_interfaces();
    let mut b = String::from("=== network interfaces ===\n");
    if ifaces.is_empty() {
        match ifaddr_error {
            Some(err) => b.push_str(&format!("(failed: {err})\n")),
            None => b.push_str("(none)\n"),
        }
        return b;
    }
    for iface in &ifaces {
        b.push_str(&iface.name);
        b.push('\n');
        if iface.flags != 0 {
            b.push_str("  flags: ");
            b.push_str(&flag_names(iface.flags));
            b.push('\n');
        }
        if let Some(mac) = &iface.mac {
            b.push_str("  mac: ");
            b.push_str(mac);
            b.push('\n');
        }
        if let Some(mtu) = &iface.mtu {
            b.push_str("  mtu: ");
            b.push_str(mtu);
            b.push('\n');
        }
        if let Some(state) = &iface.operstate {
            b.push_str("  operstate: ");
            b.push_str(state);
            b.push('\n');
        }
        for addr in &iface.addrs {
            b.push_str("  ");
            b.push_str(addr);
            b.push('\n');
        }
        if iface.rx_bytes.is_some() || iface.tx_bytes.is_some() {
            b.push_str("  rx_bytes: ");
            b.push_str(iface.rx_bytes.as_deref().unwrap_or("?"));
            b.push_str("  tx_bytes: ");
            b.push_str(iface.tx_bytes.as_deref().unwrap_or("?"));
            b.push('\n');
        }
    }
    b
}

fn memory_report(egress: &EgressReport) -> String {
    let mut b = String::new();
    b.push_str(&metadata_report());
    b.push_str("=== uptime ===\n");
    b.push_str(&uptime_report());
    b.push_str("=== free-like ===\n");
    b.push_str(&free_like());
    b.push_str("=== /proc/meminfo (excerpt) ===\n");
    b.push_str(&meminfo_excerpt());
    b.push_str("=== per-process memory detail (/proc/*/status) ===\n");
    b.push_str(&process_memory());
    b.push_str(&cgroup_report());
    b.push_str("=== environment interrogation (gen1 vs gen2) ===\n");
    b.push_str(&env_check());
    b.push_str(&metadata_service_report());
    b.push_str(&network_interfaces_report());
    b.push_str("=== ipinfo ===\n");
    b.push_str(&ipinfo_section());
    b.push_str(&egress_text(egress));
    b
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

fn json_number_or_text(text: &str) -> serde_json::Value {
    let text = text.trim();
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(number) = text.parse::<u64>() {
            return serde_json::Value::from(number);
        }
    }
    serde_json::Value::String(text.to_string())
}

fn read_number_or_text(path: &str) -> Option<serde_json::Value> {
    fs::read_to_string(path)
        .ok()
        .map(|text| json_number_or_text(text.trim()))
        .filter(|value| value.as_str() != Some(""))
}

fn stat_object(text: &str, prefixes: &[&str]) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    for line in text.lines() {
        if !prefixes.iter().any(|prefix| line.starts_with(prefix)) {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };
        map.insert(key.to_string(), json_number_or_text(value));
    }
    map
}

fn kv_object(text: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut map = serde_json::Map::new();
    if text.is_empty() {
        return None;
    }
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next()?;
        let value = parts.next()?;
        if parts.next().is_some() || map.contains_key(key) {
            return None;
        }
        map.insert(key.to_string(), json_number_or_text(value));
    }
    Some(map)
}

fn cap_text(text: &str) -> String {
    if text.chars().count() <= 240 {
        return text.to_string();
    }
    let mut end = 240;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut text = text[..end].to_string();
    text.push_str("...");
    text
}

fn memory_v2_json() -> Option<MemoryV2Json> {
    let current = read_number_or_text("/sys/fs/cgroup/memory.current");
    let max = read_number_or_text("/sys/fs/cgroup/memory.max");
    let stat = fs::read_to_string("/sys/fs/cgroup/memory.stat")
        .map(|text| {
            stat_object(
                &text,
                &[
                    "anon ",
                    "file ",
                    "slab ",
                    "kernel ",
                    "kernel_stack ",
                    "sock ",
                    "pagetables ",
                    "shmem ",
                ],
            )
        })
        .unwrap_or_default();
    if current.is_none() && max.is_none() && stat.is_empty() {
        None
    } else {
        Some(MemoryV2Json { current, max, stat })
    }
}

fn memory_v1_json() -> Option<MemoryV1Json> {
    let usage_in_bytes = read_number_or_text("/sys/fs/cgroup/memory/memory.usage_in_bytes");
    let limit_in_bytes = read_number_or_text("/sys/fs/cgroup/memory/memory.limit_in_bytes");
    let stat = fs::read_to_string("/sys/fs/cgroup/memory/memory.stat")
        .map(|text| {
            stat_object(
                &text,
                &["rss ", "cache ", "mapped_file ", "shmem ", "kernel ", "slab "],
            )
        })
        .unwrap_or_default();
    if usage_in_bytes.is_none() && limit_in_bytes.is_none() && stat.is_empty() {
        None
    } else {
        Some(MemoryV1Json {
            usage_in_bytes,
            limit_in_bytes,
            stat,
        })
    }
}

fn cgroup_hierarchies() -> Vec<CgroupHierarchyJson> {
    let Ok(text) = fs::read_to_string("/proc/self/cgroup") else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(id) = parts.next() else {
            continue;
        };
        let Some(controllers) = parts.next() else {
            continue;
        };
        let path = parts.next().unwrap_or("");
        let Ok(id) = id.parse::<u64>() else {
            continue;
        };
        let controllers = controllers
            .split(',')
            .filter(|name| !name.is_empty())
            .map(|name| name.to_string())
            .collect();
        rows.push(CgroupHierarchyJson {
            id,
            controllers,
            path: path.to_string(),
        });
    }
    rows
}

fn cgroup_cpu_files(dirs: &[String]) -> Vec<CpuFileJson> {
    let mut files = Vec::new();
    for filename in [
        "cpu.max",
        "cpu.weight",
        "cpu.max.burst",
        "cpu.stat",
        "cpu.pressure",
        "cpu.cfs_quota_us",
        "cpu.cfs_period_us",
        "cpu.shares",
        "cpuacct.usage",
        "cpuacct.usage_percpu",
        "cpuacct.stat",
        "cpuset.cpus",
        "cpuset.cpus.effective",
        "cpuset.effective_cpus",
    ] {
        let mut seen = Vec::new();
        for dir in dirs {
            let path = format!("{dir}/{filename}");
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let text = text.trim();
            if text.is_empty() || seen.iter().any(|previous| previous == text) {
                continue;
            }
            seen.push(text.to_string());
            let seconds = if filename == "cpuacct.usage" {
                text.parse::<u64>().ok().map(|ns| ns as f64 / 1_000_000_000.0)
            } else {
                None
            };
            let value = if text.contains('\n') {
                match kv_object(text) {
                    Some(fields) => serde_json::Value::Object(fields),
                    None => serde_json::Value::String(cap_text(text)),
                }
            } else if text.bytes().all(|byte| byte.is_ascii_digit()) {
                json_number_or_text(text)
            } else {
                serde_json::Value::String(cap_text(text))
            };
            files.push(CpuFileJson {
                file: filename.to_string(),
                path,
                value,
                seconds,
            });
        }
    }
    files
}

fn cgroup_json() -> CgroupJson {
    let cgroup_text = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let dirs = cpu_candidate_dirs(&cgroup_text);
    let (quota, quota_source) = match find_cpu_quota(&dirs) {
        Some((quota, source)) => (Some(quota), Some(source)),
        None => (None, None),
    };
    CgroupJson {
        hierarchies: cgroup_hierarchies(),
        memory_v2: memory_v2_json(),
        memory_v1: memory_v1_json(),
        cpu: CpuJsonReport {
            quota,
            quota_source,
            files: cgroup_cpu_files(&dirs),
        },
    }
}

fn parse_meminfo_kib(text: &str) -> BTreeMap<String, u64> {
    let keys = [
        "MemTotal:",
        "MemFree:",
        "MemAvailable:",
        "Buffers:",
        "Cached:",
        "SwapTotal:",
        "SwapFree:",
        "Slab:",
        "KernelStack:",
        "PageTables:",
    ];
    let mut map = BTreeMap::new();
    for line in text.lines() {
        if !keys.iter().any(|key| line.starts_with(key)) {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };
        if let Ok(kib) = value.parse::<u64>() {
            map.insert(key.trim_end_matches(':').to_string(), kib);
        }
    }
    map
}

fn memory_json() -> MemoryJson {
    let text = fs::read_to_string("/proc/meminfo");
    let (error, meminfo_kib) = match text {
        Ok(text) => (None, parse_meminfo_kib(&text)),
        Err(err) => (Some(err.to_string()), BTreeMap::new()),
    };
    let kib = |key: &str| meminfo_kib.get(key).copied().unwrap_or(0);
    let total = kib("MemTotal");
    let free = kib("MemFree");
    let buffers = kib("Buffers");
    let cached = kib("Cached");
    let used = total
        .saturating_sub(free)
        .saturating_sub(buffers)
        .saturating_sub(cached);
    MemoryJson {
        error,
        free: FreeJson {
            total_mib: total / 1024,
            used_mib: used / 1024,
            free_mib: free / 1024,
            shared_mib: 0,
            buff_cache_mib: (buffers + cached) / 1024,
            available_mib: kib("MemAvailable") / 1024,
        },
        meminfo_kib,
    }
}

fn uptime_json() -> UptimeJson {
    let (pid1_seconds, pid1_error) = match pid_etime_secs(1) {
        Some(seconds) => (Some(seconds), None),
        None => (None, Some("failed".to_string())),
    };
    let kernel = fs::read_to_string("/proc/uptime").ok();
    let mut kernel_seconds = None;
    let mut kernel_idle_seconds = None;
    let mut kernel_raw = None;
    if let Some(text) = kernel {
        let text = text.trim();
        let mut parts = text.split_whitespace();
        let up = parts.next().and_then(|part| part.parse::<f64>().ok());
        let idle = parts.next().and_then(|part| part.parse::<f64>().ok());
        if up.is_some() && idle.is_some() && parts.next().is_none() {
            kernel_seconds = up;
            kernel_idle_seconds = idle;
        } else if !text.is_empty() {
            kernel_raw = Some(text.to_string());
        }
    }
    UptimeJson {
        container_seconds: process_uptime_secs(),
        pid1_seconds,
        pid1_error,
        kernel_seconds,
        kernel_idle_seconds,
        kernel_raw,
    }
}

fn environment_json() -> EnvironmentJson {
    let (product_name, product_name_error, looks_like_gen2) =
        match fs::read_to_string("/sys/class/dmi/id/product_name") {
            Ok(text) => {
                let product = text.trim().to_string();
                let gen2 = product == "Google Compute Engine";
                (Some(product), None, Some(gen2))
            }
            Err(err) => (None, Some(err.to_string()), None),
        };
    let mut dmi = BTreeMap::new();
    if let Ok(dir) = fs::read_dir("/sys/class/dmi/id") {
        for entry in dir.flatten() {
            if entry.path().is_file() {
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    dmi.insert(
                        entry.file_name().to_string_lossy().into_owned(),
                        content.trim().to_string(),
                    );
                }
            }
        }
    }
    let kernel = fs::read_to_string("/proc/version")
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let cmdline = fs::read_to_string("/proc/cmdline")
        .ok()
        .map(|text| text.trim().to_string());
    let (init_argv, init_error) = match fs::read("/proc/1/cmdline") {
        Ok(buf) => {
            let args = buf
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect();
            (Some(args), None)
        }
        Err(err) => (None, Some(err.to_string())),
    };
    let mut process = None;
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        let mut name = None;
        let mut pid = None;
        let mut ppid = None;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Name:") {
                name = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("Pid:") {
                pid = rest.trim().parse().ok();
            } else if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = rest.trim().parse().ok();
            }
        }
        if name.is_some() || pid.is_some() || ppid.is_some() {
            process = Some(SelfProcessJson { name, pid, ppid });
        }
    }
    let cpus = fs::read_to_string("/proc/cpuinfo")
        .map(|text| cpuinfo_json(&text))
        .unwrap_or_default();
    let mut cgroup_mounts = Vec::new();
    if let Ok(dir) = fs::read_dir("/sys/fs/cgroup") {
        cgroup_mounts = dir
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .take(20)
            .collect();
    }
    EnvironmentJson {
        product_name,
        product_name_error,
        looks_like_gen2,
        dmi,
        kernel,
        cmdline,
        init_argv,
        init_error,
        process,
        cpus,
        cgroup_mounts,
    }
}

fn cpuinfo_json(text: &str) -> Vec<CpuInfoJson> {
    let mut cpus = Vec::new();
    let mut current: Option<CpuInfoJson> = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if key == "processor" {
            if let Some(done) = current.take() {
                cpus.push(done);
            }
            current = Some(CpuInfoJson {
                processor: value.parse().ok(),
                model_name: None,
                flags: Vec::new(),
                hypervisor: None,
            });
            continue;
        }
        let Some(slot) = current.as_mut() else {
            continue;
        };
        match key {
            "model name" => slot.model_name = Some(value.to_string()),
            "flags" => {
                slot.flags = value.split_whitespace().map(|flag| flag.to_string()).collect();
            }
            "hypervisor" => slot.hypervisor = Some(value.to_string()),
            _ => {}
        }
    }
    if let Some(done) = current {
        cpus.push(done);
    }
    cpus
}

fn parse_iface_addr(formatted: &str) -> IfaceAddrJson {
    let (family, rest) = formatted.split_once(' ').unwrap_or(("unknown", formatted));
    let (address, prefix) = match rest.split_once('/') {
        Some((address, bits)) => (address.to_string(), bits.parse().ok()),
        None => (rest.to_string(), None),
    };
    IfaceAddrJson {
        family: family.to_string(),
        address,
        prefix,
    }
}

fn flag_list(flags: u32) -> Vec<&'static str> {
    let mut names = Vec::new();
    for (bit, name) in [
        (libc::IFF_UP, "up"),
        (libc::IFF_BROADCAST, "broadcast"),
        (libc::IFF_LOOPBACK, "loopback"),
        (libc::IFF_POINTOPOINT, "pointopoint"),
        (libc::IFF_RUNNING, "running"),
        (libc::IFF_MULTICAST, "multicast"),
    ] {
        if flags & (bit as u32) != 0 {
            names.push(name);
        }
    }
    names
}

fn network_json() -> NetworkJson {
    let (ifaces, ifaddr_error) = collect_interfaces();
    let error = if ifaces.is_empty() {
        Some(ifaddr_error.unwrap_or_else(|| "none".to_string()))
    } else {
        None
    };
    let interfaces = ifaces
        .into_iter()
        .map(|iface| IfaceJson {
            name: iface.name,
            flags: flag_list(iface.flags),
            flags_raw: (iface.flags != 0).then_some(iface.flags),
            mac: iface.mac,
            mtu: iface.mtu.and_then(|mtu| mtu.parse().ok()),
            operstate: iface.operstate,
            addresses: iface.addrs.iter().map(|addr| parse_iface_addr(addr)).collect(),
            rx_bytes: iface.rx_bytes.and_then(|value| value.parse().ok()),
            tx_bytes: iface.tx_bytes.and_then(|value| value.parse().ok()),
        })
        .collect();
    NetworkJson { error, interfaces }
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

fn processes_json() -> Vec<ProcessJson> {
    process_records()
        .into_iter()
        .map(|proc| ProcessJson {
            pid: proc.pid.parse().unwrap_or(0),
            name: proc.name,
            rss_kib: proc.rss_kib,
            vsz_kib: proc.vsz_kib,
            anon_kib: proc.anon_kib,
            file_kib: proc.file_kib,
            shmem_kib: proc.shmem_kib,
        })
        .collect()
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
struct FreeJson {
    total_mib: u64,
    used_mib: u64,
    free_mib: u64,
    shared_mib: u64,
    buff_cache_mib: u64,
    available_mib: u64,
}

#[derive(serde::Serialize)]
struct MemoryJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    free: FreeJson,
    meminfo_kib: BTreeMap<String, u64>,
}

#[derive(serde::Serialize)]
struct UptimeJson {
    container_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid1_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid1_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel_idle_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel_raw: Option<String>,
}

#[derive(serde::Serialize)]
struct ProcessJson {
    pid: u64,
    name: String,
    rss_kib: u64,
    vsz_kib: u64,
    anon_kib: u64,
    file_kib: u64,
    shmem_kib: u64,
}

#[derive(serde::Serialize)]
struct CgroupHierarchyJson {
    id: u64,
    controllers: Vec<String>,
    path: String,
}

#[derive(serde::Serialize)]
struct MemoryV2Json {
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    stat: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Serialize)]
struct MemoryV1Json {
    #[serde(skip_serializing_if = "Option::is_none")]
    usage_in_bytes: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit_in_bytes: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    stat: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Serialize)]
struct CpuFileJson {
    file: String,
    path: String,
    value: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    seconds: Option<f64>,
}

#[derive(serde::Serialize)]
struct CpuJsonReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    quota: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_source: Option<String>,
    files: Vec<CpuFileJson>,
}

#[derive(serde::Serialize)]
struct CgroupJson {
    hierarchies: Vec<CgroupHierarchyJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_v2: Option<MemoryV2Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_v1: Option<MemoryV1Json>,
    cpu: CpuJsonReport,
}

#[derive(serde::Serialize)]
struct SelfProcessJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ppid: Option<u64>,
}

#[derive(serde::Serialize)]
struct CpuInfoJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    processor: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    flags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hypervisor: Option<String>,
}

#[derive(serde::Serialize)]
struct EnvironmentJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    product_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    product_name_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    looks_like_gen2: Option<bool>,
    dmi: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cmdline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    init_argv: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    init_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process: Option<SelfProcessJson>,
    cpus: Vec<CpuInfoJson>,
    cgroup_mounts: Vec<String>,
}

#[derive(serde::Serialize)]
struct IfaceAddrJson {
    family: String,
    address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<u32>,
}

#[derive(serde::Serialize)]
struct IfaceJson {
    name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    flags: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flags_raw: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mtu: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operstate: Option<String>,
    addresses: Vec<IfaceAddrJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rx_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tx_bytes: Option<u64>,
}

#[derive(serde::Serialize)]
struct NetworkJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    interfaces: Vec<IfaceJson>,
}

#[derive(serde::Serialize)]
struct MetadataItemJson {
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
struct IpinfoJson {
    url: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetched_seconds_ago: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn memory_report_json(egress: &EgressReport) -> String {
    #[derive(serde::Serialize)]
    struct MemJson<'a> {
        instance: InstanceJson,
        uptime: UptimeJson,
        memory: MemoryJson,
        processes: Vec<ProcessJson>,
        cgroup: CgroupJson,
        environment: EnvironmentJson,
        metadata: Vec<MetadataItemJson>,
        network_interfaces: NetworkJson,
        ipinfo: IpinfoJson,
        egress: &'a EgressReport,
    }
    #[derive(serde::Serialize)]
    struct InstanceJson {
        id: ProbeField,
        region: ProbeField,
        zone: ProbeField,
        ip: ProbeField,
    }

    let value = MemJson {
        instance: InstanceJson {
            id: probe_field(metadata_get("/computeMetadata/v1/instance/id")),
            region: probe_field(metadata_get("/computeMetadata/v1/instance/region")),
            zone: probe_field(metadata_get("/computeMetadata/v1/instance/zone")),
            ip: probe_field(metadata_get(
                "/computeMetadata/v1/instance/network-interfaces/0/ip",
            )),
        },
        uptime: uptime_json(),
        memory: memory_json(),
        processes: processes_json(),
        cgroup: cgroup_json(),
        environment: environment_json(),
        metadata: metadata_entries().iter().map(metadata_json).collect(),
        network_interfaces: network_json(),
        ipinfo: ipinfo_json(),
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

const EGRESS_BUDGET: Duration = Duration::from_secs(2);
const DNS_QUERY: &[u8] = &[
    0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, b'd', b'i',
    b'a', b'l', b'p', b'a', b'd', 0x03, b'c', b'o', b'm', 0x00, 0x00, 0x01, 0x00, 0x01,
];

#[derive(Clone)]
enum EgressProto {
    Tcp,
    Udp,
    Http {
        host: &'static str,
        path: &'static str,
        allowed: &'static [u16],
    },
}

#[derive(Clone)]
struct EgressTarget {
    ip: &'static str,
    port: u16,
    proto: EgressProto,
}

#[derive(Clone, serde::Serialize)]
struct EgressProbe {
    proto: &'static str,
    ip: &'static str,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'static str>,
    ok: bool,
    millis: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
}

#[derive(Clone, serde::Serialize)]
struct EgressReport {
    status: &'static str,
    ok: usize,
    total: usize,
    probes: Vec<EgressProbe>,
}

fn egress_targets() -> [EgressTarget; 4] {
    [
        EgressTarget {
            ip: "1.1.1.1",
            port: 53,
            proto: EgressProto::Udp,
        },
        EgressTarget {
            ip: "9.9.9.9",
            port: 443,
            proto: EgressProto::Tcp,
        },
        EgressTarget {
            ip: "208.67.222.222",
            port: 53,
            proto: EgressProto::Udp,
        },
        EgressTarget {
            ip: "104.16.132.229",
            port: 80,
            proto: EgressProto::Http {
                host: "cp.cloudflare.com",
                path: "/generate_204",
                allowed: &[204],
            },
        },
    ]
}

fn egress_status(ok: usize, total: usize) -> &'static str {
    if total == 0 || ok == 0 {
        "failed"
    } else if ok == total {
        "all"
    } else {
        "partial"
    }
}

fn probe_names(target: &EgressTarget) -> (&'static str, Option<&'static str>, Option<&'static str>) {
    match target.proto {
        EgressProto::Udp => ("UDP", None, None),
        EgressProto::Tcp => ("TCP", None, None),
        EgressProto::Http { host, path, .. } => ("HTTP", Some(host), Some(path)),
    }
}

fn missed_probe(target: &EgressTarget, millis: f64) -> EgressProbe {
    let (proto, host, path) = probe_names(target);
    EgressProbe {
        proto,
        ip: target.ip,
        port: target.port,
        host,
        path,
        ok: false,
        millis,
        bytes: None,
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
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(Duration::from_secs(1), tokio::net::TcpStream::connect(&addr)).await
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

async fn probe_one(target: EgressTarget) -> EgressProbe {
    let started = Instant::now();
    let (proto, host, path) = probe_names(&target);
    let (ok, bytes) = match target.proto {
        EgressProto::Udp => try_udp(target.ip, target.port).await,
        EgressProto::Tcp => (
            try_tcp(target.ip, target.port, false, None, "/", None).await,
            None,
        ),
        EgressProto::Http {
            host,
            path,
            allowed,
        } => (
            try_tcp(target.ip, target.port, true, Some(host), path, Some(allowed)).await,
            None,
        ),
    };
    let millis = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
    EgressProbe {
        proto,
        ip: target.ip,
        port: target.port,
        host,
        path,
        ok,
        millis,
        bytes,
    }
}

async fn egress_probe() -> EgressReport {
    let targets = egress_targets();
    let total = targets.len();
    let mut set = tokio::task::JoinSet::new();
    for (index, target) in targets.iter().cloned().enumerate() {
        set.spawn(async move { (index, probe_one(target).await) });
    }
    let mut slots = vec![None; total];
    let deadline = tokio::time::Instant::now() + EGRESS_BUDGET;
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
    let probes: Vec<EgressProbe> = slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| slot.unwrap_or_else(|| missed_probe(&targets[index], 2000.0)))
        .collect();
    let ok = probes.iter().filter(|probe| probe.ok).count();
    let status = egress_status(ok, total);
    println!("egress: {status} {ok}/{total}");
    let _ = io::stdout().flush();
    EgressReport {
        status,
        ok,
        total,
        probes,
    }
}

fn egress_text(report: &EgressReport) -> String {
    let mut out = format!(
        "=== egress ===\nstatus: {}\nok: {}/{}\n",
        report.status, report.ok, report.total
    );
    for probe in &report.probes {
        let mark = if probe.ok { "ok" } else { "failed" };
        let target = match (probe.host, probe.path) {
            (Some(host), Some(path)) => format!("{host}{path} "),
            _ => String::new(),
        };
        let bytes = probe
            .bytes
            .map(|n| format!(" {n} bytes"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{} {}:{} {target}{mark} {:.1}ms{bytes}\n",
            probe.proto, probe.ip, probe.port, probe.millis
        ));
    }
    out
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
    let egress = egress_probe().await;
    let json_body = {
        #[derive(serde::Serialize)]
        struct RootJson<'a> {
            status: &'static str,
            egress: &'a str,
            probes: &'a [EgressProbe],
        }
        match serde_json::to_string(&RootJson {
            status: "ok",
            egress: egress.status,
            probes: &egress.probes,
        }) {
            Ok(body) => format!("{body}\n"),
            Err(_) => format!("{{\"status\":\"ok\",\"egress\":\"{}\"}}\n", egress.status),
        }
    };
    // Text stays `ok` so exit-and-check.py still matches the body.
    text_or_json(wants_json(&headers, query.as_deref()), "ok\n".to_string(), json_body)
}

async fn mem_handler(headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    let json = wants_json(&headers, query.as_deref());
    let egress = egress_probe().await;
    let body = tokio::task::spawn_blocking(move || {
        if json {
            memory_report_json(&egress)
        } else {
            memory_report(&egress)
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
    let segment_mb = if block_mb > 0 { block_mb.min(mb) } else { (mb + 9) / 10 };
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
    let Some(mb) = std::env::var("MEMPROBE_MB").ok().and_then(|value| value.parse().ok()) else {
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

async fn consume_handler(Query(params): Query<ConsumeParams>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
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
    println!(
        "signals: handlers installed; SIGKILL (9) and SIGSTOP cannot be caught"
    );
    let _ = io::stdout().flush();
}

fn app() -> Router {
    let routes = Router::new()
        .route("/", get(root_handler))
        .route("/mem", get(mem_handler))
        .route("/consume", get(consume_handler))
        .route("/exitnow", get(exit_handler));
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
    note_process_start();
    install_signal_handlers();
    println!("memprobe starting (pid {})", std::process::id());
    let _ = io::stdout().flush();

    if std::env::var("MEMPROBE_CONSUME_WORKER").ok().as_deref() == Some("1") {
        std::process::exit(consume_worker());
    }

    println!("ipinfo: fetching {IPINFO_URL}");
    let _ = io::stdout().flush();
    tokio::task::spawn_blocking(refresh_ipinfo)
        .await
        .unwrap_or_else(|err| println!("ipinfo: refresh task failed: {err}"));
    tokio::spawn(async {
        loop {
            sleep(IPINFO_REFRESH).await;
            if let Err(err) = tokio::task::spawn_blocking(refresh_ipinfo).await {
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
mod tests {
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
            "projects/223907404811/regions/us-central1".to_string(),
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
}
