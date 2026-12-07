//! Container, pid 1, and kernel uptime.

use std::fs;
use std::sync::OnceLock;
use std::time::Instant;

fn read_file(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("(failed: {e})\n"))
}

fn read_file_trim(path: &str) -> String {
    read_file(path).trim().to_string()
}

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

pub fn note_process_start() {
    let _ = PROCESS_START.set(Instant::now());
}

fn process_uptime_secs() -> f64 {
    PROCESS_START
        .get()
        .map(|start| start.elapsed().as_secs_f64())
        .unwrap_or(0.0)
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

#[derive(serde::Serialize)]
pub struct UptimeJson {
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

pub fn text() -> String {
    format!("=== uptime ===\n{}", uptime_report())
}

pub fn json() -> UptimeJson {
    uptime_json()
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
}
