//! 小工具：单位格式化、本机信息、默认路径。

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::time::Duration;

pub fn fmt_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

pub fn fmt_speed(bytes_per_sec: f64) -> String {
    format!("{}/s", fmt_bytes(bytes_per_sec.max(0.0) as u64))
}

/// 粗略估算剩余时间，仅用于界面提示。
pub fn eta(done: u64, total: u64, elapsed: Duration) -> Option<Duration> {
    if done == 0 || total == 0 || done >= total {
        return None;
    }
    let secs = elapsed.as_secs_f64();
    if secs < 0.2 {
        return None;
    }
    let rate = done as f64 / secs;
    if rate <= 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        total.saturating_sub(done) as f64 / rate,
    ))
}

/// Unix 毫秒时间戳 -> 本地时间字符串（空串表示未知）。
pub fn fmt_mtime(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        _ => String::new(),
    }
}

pub fn fmt_duration(d: Duration) -> String {    let s = d.as_secs();
    if s >= 3600 {
        format!("{} 小时 {} 分", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{} 分 {} 秒", s / 60, s % 60)
    } else if s >= 1 {
        format!("{s} 秒")
    } else {
        format!("{} 毫秒", d.as_millis())
    }
}

/// 本机对外使用的 IPv4（用 UDP connect 取路由源地址，不会真的发包）。
pub fn local_ipv4() -> IpAddr {
    let probe = |target: &str| -> Option<IpAddr> {
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.connect(target).ok()?;
        match sock.local_addr().ok()? {
            SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(IpAddr::V4(*a.ip())),
            _ => None,
        }
    };
    probe("8.8.8.8:80")
        .or_else(|| probe("114.114.114.114:53"))
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

pub fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".into())
}

pub fn os_name() -> String {
    std::env::consts::OS.to_string()
}

/// 默认浏览起始目录：用户主目录。
pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// 列出可用的磁盘根（Windows 为 C:\ 等；类 Unix 只有 /）。
pub fn roots() -> Vec<PathBuf> {
    if cfg!(windows) {
        let mut v = Vec::new();
        for c in b'A'..=b'Z' {
            let p = PathBuf::from(format!("{}:\\", c as char));
            if p.is_dir() {
                v.push(p);
            }
        }
        if v.is_empty() {
            v.push(PathBuf::from("C:\\"));
        }
        v
    } else {
        vec![PathBuf::from("/")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_formatting() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(999), "999 B");
        assert_eq!(fmt_bytes(1024), "1.00 KiB");
        assert_eq!(fmt_bytes(1024 * 1024 * 3 / 2), "1.50 MiB");
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(fmt_duration(Duration::from_millis(400)), "400 毫秒");
        assert_eq!(fmt_duration(Duration::from_secs(65)), "1 分 5 秒");
        assert_eq!(fmt_duration(Duration::from_secs(3700)), "1 小时 1 分");
    }
}
