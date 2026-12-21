//! LAN IPv4 discovery with smart prioritization of Wi-Fi / Ethernet over VPN/virtual adapters.

use serde::Serialize;
use std::collections::HashMap;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::windows::process::CommandExt;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize)]
pub struct NetworkInterface {
    pub ip: String,
    pub name: String,
    #[serde(skip_serializing)]
    pub score: i32,
}

const VIRTUAL_KEYWORDS: &[&str] = &[
    "vethernet",
    "wsl",
    "hyper-v",
    "docker",
    "vmware",
    "virtualbox",
    "vbox",
    "tailscale",
    "zerotier",
    "wireguard",
    "wintun",
    "amnezia",
    "openvpn",
    "tap-",
    "tun",
    "loopback",
    "bluetooth",
];

const PREFERRED_KEYWORDS: &[&str] = &[
    "wi-fi",
    "wifi",
    "wireless",
    "wlan",
    "ethernet",
    "беспроводн",
    "локальн",
];

fn score_interface(ip: &str, name: &str, default_ip: Option<&str>) -> i32 {
    let Ok(addr) = ip.parse::<Ipv4Addr>() else {
        return -1000;
    };
    if addr.is_loopback() || addr.is_link_local() || addr.is_multicast() {
        return -500;
    }

    let mut score = 0;
    let low = name.to_lowercase();

    if default_ip == Some(ip) {
        score += 120;
    }

    if addr.is_private() {
        score += 50;
        let o = addr.octets();
        if o[0] == 192 && o[1] == 168 {
            score += 40;
        } else if o[0] == 10 {
            score += 20;
        } else if o[0] == 172 {
            score += 5;
        }
    }

    let o = addr.octets();
    // 100.64.0.0/10 (CGNAT / Tailscale)
    if o[0] == 100 && (o[1] & 0xC0) == 64 {
        score -= 100;
    }
    // 198.18.0.0/15 (VPN TUN)
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        score -= 150;
    }

    if PREFERRED_KEYWORDS.iter().any(|k| low.contains(k)) {
        score += 60;
    }
    if VIRTUAL_KEYWORDS.iter().any(|k| low.contains(k)) {
        score -= 120;
    }

    score
}

fn get_default_route_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip().to_string();
    if ip.starts_with("127.") {
        None
    } else {
        Some(ip)
    }
}

fn decode_cp866_or_utf8(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    // Decode CP866 (Russian Windows console output) cleanly without extra crates
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x00..=0x7F => b as char,
            0x80..=0xAF => char::from_u32(0x0410 + (b - 0x80) as u32).unwrap_or('?'),
            0xE0..=0xEF => char::from_u32(0x0440 + (b - 0xE0) as u32).unwrap_or('?'),
            0xF0 => 'Ё',
            0xF1 => 'ё',
            _ => ' ',
        };
        out.push(ch);
    }
    out
}

fn parse_ipconfig() -> Vec<(String, String)> {
    let mut results = Vec::new();
    let Ok(output) = Command::new("ipconfig")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return results;
    };

    let text = decode_cp866_or_utf8(&output.stdout);
    let mut current_adapter = "Network".to_string();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !line.starts_with(' ') && trimmed.ends_with(':') {
            current_adapter = trimmed.trim_end_matches(':').trim().to_string();
            continue;
        }
        if line.contains("IPv4") {
            if let Some((_, rhs)) = line.split_once(':') {
                let candidate = rhs
                    .trim()
                    .split(|c: char| !c.is_ascii_digit() && c != '.')
                    .next()
                    .unwrap_or("");
                if candidate.parse::<Ipv4Addr>().is_ok() {
                    results.push((candidate.to_string(), current_adapter.clone()));
                }
            }
        }
    }
    results
}

pub fn discover_lan_interfaces() -> Vec<NetworkInterface> {
    let default_ip = get_default_route_ip();
    let mut found: HashMap<String, String> = HashMap::new();

    for (ip, name) in parse_ipconfig() {
        found.entry(ip).or_insert(name);
    }

    if let Some(ref dip) = default_ip {
        found.entry(dip.clone()).or_insert_with(|| "Default Route".to_string());
    }

    let mut list: Vec<NetworkInterface> = found
        .into_iter()
        .filter(|(ip, _)| !ip.starts_with("127.") && !ip.starts_with("169.254."))
        .map(|(ip, name)| {
            let score = score_interface(&ip, &name, default_ip.as_deref());
            NetworkInterface { ip, name, score }
        })
        .collect();

    list.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.ip.cmp(&b.ip)));

    if list.is_empty() {
        list.push(NetworkInterface {
            ip: "127.0.0.1".to_string(),
            name: "Loopback".to_string(),
            score: 0,
        });
    }

    list
}
