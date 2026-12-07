//! Memory totals from /proc/meminfo.

use std::collections::BTreeMap;
use std::fs;

fn read_file(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("(failed: {e})\n"))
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
    let used = total
        .saturating_sub(free)
        .saturating_sub(buffers)
        .saturating_sub(cached);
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
    mem.lines()
        .filter(|l| keys.iter().any(|k| l.starts_with(k)))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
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
pub struct MemoryJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    free: FreeJson,
    meminfo_kib: BTreeMap<String, u64>,
}

pub fn text() -> String {
    let mut out = String::from("=== free-like ===\n");
    out.push_str(&free_like());
    out.push_str("=== /proc/meminfo (excerpt) ===\n");
    out.push_str(&meminfo_excerpt());
    out
}

pub fn json() -> MemoryJson {
    memory_json()
}

#[cfg(test)]
mod tests {
    #[test]
    fn meminfo_excerpt_keeps_the_named_counters() {
        let mem = super::parse_meminfo_kib(
            "MemTotal:       2048 kB\nMemFree:         512 kB\nMemAvailable:   1024 kB\nBuffers:         128 kB\nCached:          256 kB\n",
        );
        assert_eq!(mem.get("MemTotal"), Some(&2048));
        assert_eq!(mem.get("Cached"), Some(&256));
    }
}
