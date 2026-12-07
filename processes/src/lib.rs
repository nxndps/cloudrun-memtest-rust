//! Per-process memory from /proc/*/status.

use std::fs;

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
                    rss_kib = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("VmSize:") {
                    vsz_kib = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssAnon:") {
                    anon_kib = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssFile:") {
                    file_kib = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("RssShmem:") {
                    shmem_kib = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0);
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
pub struct ProcessJson {
    pid: u64,
    name: String,
    rss_kib: u64,
    vsz_kib: u64,
    anon_kib: u64,
    file_kib: u64,
    shmem_kib: u64,
}

pub fn text() -> String {
    format!(
        "=== per-process memory detail (/proc/*/status) ===\n{}",
        process_memory()
    )
}

pub fn json() -> Vec<ProcessJson> {
    processes_json()
}
