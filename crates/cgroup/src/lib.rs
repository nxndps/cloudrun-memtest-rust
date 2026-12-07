//! Memory and CPU cgroup files.

use std::fs;

fn read_file(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("(failed: {e})\n"))
}

fn read_file_trim(path: &str) -> String {
    read_file(path).trim().to_string()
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
        let names: Vec<&str> = controllers
            .split(',')
            .filter(|name| !name.is_empty())
            .collect();
        if !names
            .iter()
            .any(|name| *name == "cpu" || *name == "cpuacct" || *name == "cpuset")
        {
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
        if [
            "anon ",
            "file ",
            "slab ",
            "kernel ",
            "kernel_stack ",
            "sock ",
            "pagetables ",
            "shmem ",
        ]
        .iter()
        .any(|p| line.starts_with(p))
        {
            b.push_str(line);
            b.push('\n');
        }
    }

    b.push_str("=== cgroup memory (v1-style) ===\n");
    b.push_str("usage_in_bytes: ");
    b.push_str(&read_file_trim(
        "/sys/fs/cgroup/memory/memory.usage_in_bytes",
    ));
    b.push('\n');
    b.push_str("limit_in_bytes: ");
    b.push_str(&read_file_trim(
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ));
    b.push('\n');
    b.push_str("--- memory.stat (key fields) ---\n");
    let stat1 = read_file("/sys/fs/cgroup/memory/memory.stat");
    for line in stat1.lines() {
        if [
            "rss ",
            "cache ",
            "mapped_file ",
            "shmem ",
            "kernel ",
            "slab ",
        ]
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
                &[
                    "rss ",
                    "cache ",
                    "mapped_file ",
                    "shmem ",
                    "kernel ",
                    "slab ",
                ],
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
                text.parse::<u64>()
                    .ok()
                    .map(|ns| ns as f64 / 1_000_000_000.0)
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
pub struct CgroupJson {
    hierarchies: Vec<CgroupHierarchyJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_v2: Option<MemoryV2Json>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_v1: Option<MemoryV1Json>,
    cpu: CpuJsonReport,
}

pub fn text() -> String {
    cgroup_report()
}

pub fn json() -> CgroupJson {
    cgroup_json()
}

#[cfg(test)]
mod tests {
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
        assert!(dirs
            .iter()
            .any(|dir| dir == "/sys/fs/cgroup/cpu/container0"));
        assert!(dirs
            .iter()
            .any(|dir| dir == "/sys/fs/cgroup/cpuacct/container0"));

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
        assert_eq!(
            super::quota_from_cpu_max("max 100000"),
            Some("max".to_string())
        );
        assert_eq!(
            super::quota_from_cpu_max("200000 100000"),
            Some("2.000 cpu".to_string())
        );
        assert_eq!(
            super::quota_from_cfs("-1\n", "100000\n"),
            Some("max".to_string())
        );
        assert_eq!(
            super::quota_from_cfs("100000", "100000"),
            Some("1.000 cpu".to_string())
        );
    }
}
