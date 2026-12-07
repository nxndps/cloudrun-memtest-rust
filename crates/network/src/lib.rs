//! Network interfaces from getifaddrs, sysfs, and /proc/net/dev.

use std::fs;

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
            Some(prefix_len(
                &u32::from_be(netmask.sin_addr.s_addr).to_be_bytes(),
            ))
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
            addresses: iface
                .addrs
                .iter()
                .map(|addr| parse_iface_addr(addr))
                .collect(),
            rx_bytes: iface.rx_bytes.and_then(|value| value.parse().ok()),
            tx_bytes: iface.tx_bytes.and_then(|value| value.parse().ok()),
        })
        .collect();
    NetworkJson { error, interfaces }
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
pub struct NetworkJson {
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    interfaces: Vec<IfaceJson>,
}

pub fn text() -> String {
    network_interfaces_report()
}

pub fn json() -> NetworkJson {
    network_json()
}

#[cfg(test)]
mod tests {
    #[test]
    fn addresses_keep_family_and_prefix() {
        let addr = super::parse_iface_addr("inet 169.254.8.1/16");
        assert_eq!(addr.family, "inet");
        assert_eq!(addr.address, "169.254.8.1");
        assert_eq!(addr.prefix, Some(16));
    }
}
