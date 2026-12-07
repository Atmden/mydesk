use std::net::{IpAddr, UdpSocket};
use std::time::{SystemTime, UNIX_EPOCH};

use rand::Rng;

pub fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

pub fn os_name() -> String {
    match std::env::consts::OS {
        "windows" => "Windows".into(),
        "linux" => "Linux".into(),
        "macos" => "macOS".into(),
        other => other.into(),
    }
}

/// Path separator used by the given OS name (as reported in `HostInfo`).
pub fn path_separator(os: &str) -> char {
    if os == "Windows" {
        '\\'
    } else {
        '/'
    }
}

/// Primary outbound IPv4/IPv6 address (no packets are sent).
pub fn local_ip() -> Option<IpAddr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Random one-time password without easily confused characters.
pub fn generate_otp() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = rand::thread_rng();
    (0..8)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Splits `host[:port]` (IPv6 in brackets) and applies `default_port`.
pub fn split_host_port(s: &str, default_port: u16) -> (String, u16) {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port);
            return (host.to_string(), port);
        }
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => match port.parse() {
            Ok(p) => (host.to_string(), p),
            Err(_) => (s.to_string(), default_port),
        },
        _ => (s.to_string(), default_port),
    }
}

/// Normalizes a user-entered ID ("123 456 789" -> "123456789").
pub fn normalize_id(id: &str) -> String {
    id.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Formats an ID in groups of three digits for display.
pub fn format_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    chars
        .chunks(3)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_port() {
        assert_eq!(split_host_port("example.com", 1), ("example.com".into(), 1));
        assert_eq!(
            split_host_port("example.com:99", 1),
            ("example.com".into(), 99)
        );
        assert_eq!(split_host_port("[::1]:5", 1), ("::1".into(), 5));
        assert_eq!(split_host_port("::1", 1), ("::1".into(), 1));
        assert_eq!(format_id("123456789"), "123 456 789");
        assert_eq!(normalize_id(" 123 456 789 "), "123456789");
        assert_eq!(generate_otp().len(), 8);
    }
}
