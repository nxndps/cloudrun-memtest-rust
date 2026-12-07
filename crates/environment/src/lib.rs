//! Host details that distinguish Cloud Run Gen1 from Gen2.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;

fn read_file(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| format!("(failed: {e})\n"))
}

fn read_file_trim(path: &str) -> String {
    read_file(path).trim().to_string()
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
        Err(e) => b.push_str(&format!(
            "product_name: missing ({e}) — typical of Gen1/gVisor\n"
        )),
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
                slot.flags = value
                    .split_whitespace()
                    .map(|flag| flag.to_string())
                    .collect();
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
pub struct EnvironmentJson {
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

pub fn text() -> String {
    format!(
        "=== environment interrogation (gen1 vs gen2) ===\n{}",
        env_check()
    )
}

pub fn json() -> EnvironmentJson {
    environment_json()
}

#[cfg(test)]
mod tests {
    #[test]
    fn cpuinfo_splits_processors() {
        let cpus = super::cpuinfo_json(
            "processor : 0\nmodel name : Test CPU\nflags : fpu hypervisor\nhypervisor : kvm\n",
        );
        assert_eq!(cpus.len(), 1);
        assert_eq!(cpus[0].processor, Some(0));
        assert_eq!(
            cpus[0].flags,
            vec!["fpu".to_string(), "hypervisor".to_string()]
        );
    }
}
