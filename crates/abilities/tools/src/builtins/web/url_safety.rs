//! 出站 URL 共用安全工具 —— 给 `web_fetch` / `web_search` 等 builtin
//! 共享的 SSRF 黑名单 + URL 消毒纯函数。
//!
//! 设计要点:
//! - 所有函数都是纯函数,无 `ToolError` 依赖,可以无副作用地被任何工具复用。
//! - 把 `is_blocked_host` / `is_blocked_ip` / `is_blocked_v4` /
//!   `is_blocked_v6` / `is_cgnat_v4` / `is_multicast_v4` /
//!   `is_reserved_v4` 与 `sanitize_url_for_metadata` 集中到本模块,
//!   避免在每个 builtin 里重复实现,产生多份不同步的 URL 校验/消毒逻辑。
//!
//! 黑名单覆盖范围(参考 web_fetch 模块 doc):
//! - IPv4:loopback / RFC1918 / link-local / unspecified / broadcast /
//!   documentation / CGNAT(RFC 6598) / multicast / reserved。
//! - IPv6:loopback / unspecified / ULA(fc00::/7)/ link-local(fe80::/10)/
//!   multicast(ff00::/8)。
//! - 字面量:`localhost` / `ip6-localhost` / `ip6-loopback`。
//!
//! v1.7:hostname → 私网 IP 的解析后比对已由 `web_fetch` 的
//! `resolve_and_validate_host` 闭环(本模块提供 `is_blocked_ip` 纯函数);
//! 本模块仍只做字符串/字面量层面的判定,保持无副作用。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

/// SSRF 防护:对 host 字符串做白名单/黑名单校验。
///
/// 返回 `true` 当 host 命中任意内网/loopback/multicast/reserved 范围。
///
/// `url::Url::host_str()` 对 IPv6 字面量返回**带方括号**的形式(如
/// `"[::1]"`、`"[fe80::1%eth0]"`),需要先剥方括号;IPv6 zone-id
/// (`fe80::1%eth0`)还要再剥 `%eth0` 后缀才能 parse 成 `Ipv6Addr`。
///
/// host 是域名(非 IP 字面量)时恒返回 `false` —— 解析后比对由
/// `web_fetch::resolve_and_validate_host` 负责。
pub fn is_blocked_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    if lower.contains('\\') || lower.is_empty() {
        return true;
    }
    let normalized = lower.trim_end_matches('.');
    if matches!(
        normalized,
        "localhost" | "ip6-localhost" | "ip6-loopback" | "0.0.0.0" | "::"
    ) || normalized.ends_with(".localhost")
    {
        return true;
    }
    // IPv6 字面量:剥方括号 → `::1` / `fe80::1%eth0`
    let without_brackets = normalized
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(normalized);
    // IPv6 zone-id 剥离:`fe80::1%eth0` → `fe80::1`
    let host_no_zone = without_brackets
        .split('%')
        .next()
        .unwrap_or(without_brackets);
    if let Ok(ip) = host_no_zone.parse::<IpAddr>() {
        return is_blocked_ip(&ip);
    }
    // 识别八进制/十六进制/单整数 IPv4 变形（如 0177.0.0.1、0x7f000001、2130706433）。
    if let Some(v4) = parse_nonstandard_ipv4(host_no_zone) {
        return is_blocked_v4(&v4);
    }
    // host 是 hostname(不是 IP 字面量):解析后比对见 web_fetch::resolve_and_validate_host。
    false
}

/// 解析非标准进制/段数的 IPv4 字面量（十进制整数 / 十六进制 / 八进制分段），防止直接传串绕过标准解析。
fn parse_nonstandard_ipv4(raw: &str) -> Option<Ipv4Addr> {
    fn parse_part(part: &str) -> Option<u32> {
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (!hex.is_empty()).then(|| u32::from_str_radix(hex, 16).ok())?
        } else if part.len() > 1 && part.starts_with('0') {
            u32::from_str_radix(&part[1..], 8).ok()
        } else {
            part.parse::<u32>().ok()
        }
    }
    let parts: Vec<&str> = raw.split('.').collect();
    match parts.as_slice() {
        [a] => parse_part(a).map(Ipv4Addr::from),
        [a, b] => {
            let va = parse_part(a)?;
            let vb = parse_part(b)?;
            (va <= 0xff && vb <= 0x00ff_ffff).then(|| Ipv4Addr::from((va << 24) | vb))
        }
        [a, b, c] => {
            let va = parse_part(a)?;
            let vb = parse_part(b)?;
            let vc = parse_part(c)?;
            (va <= 0xff && vb <= 0xff && vc <= 0xffff)
                .then(|| Ipv4Addr::from((va << 24) | (vb << 16) | vc))
        }
        [a, b, c, d] => {
            let va = parse_part(a)?;
            let vb = parse_part(b)?;
            let vc = parse_part(c)?;
            let vd = parse_part(d)?;
            (va <= 0xff && vb <= 0xff && vc <= 0xff && vd <= 0xff)
                .then(|| Ipv4Addr::new(va as u8, vb as u8, vc as u8, vd as u8))
        }
        _ => None,
    }
}

pub fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

pub fn is_blocked_v4(v4: &Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()                // 127.0.0.0/8
        || v4.is_private()          // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local()       // 169.254/16(涵盖 AWS/GCP/Azure metadata)
        || o[0] == 0                // 0.0.0.0/8（Linux 上可路由至本机回环）
        || v4.is_broadcast()        // 255.255.255.255
        || v4.is_documentation()    // 192.0.2/24, 198.51.100/24, 203.0.113/24
        || is_cgnat_v4(v4)          // 100.64.0.0/10(RFC 6598,共享地址空间，含阿里云 100.100.100.200)
        || is_multicast_v4(v4)      // 224.0.0.0/4
        || is_reserved_v4(v4) // 240.0.0.0/4
}

pub fn is_blocked_v6(v6: &Ipv6Addr) -> bool {
    let seg = v6.segments();
    // 修复原因：IPv4 映射地址与过渡协议地址可连接 IPv4 内网，必须拆解或整段阻断。
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_v4(&v4);
    }
    if let Some(v4) = v6.to_ipv4() {
        return is_blocked_v4(&v4);
    }
    // NAT64 well-known 64:ff9b::/96 -> 末尾 32 位为 IPv4
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        return true;
    }
    // NAT64 local-use 64:ff9b:1::/48、6to4 2002::/16、Teredo 2001::/32
    if (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
        || seg[0] == 0x2002
        || (seg[0] == 0x2001 && seg[1] == 0x0000)
    {
        return true;
    }
    v6.is_loopback()
        || v6.is_unspecified()
        || (seg[0] & 0xfe00) == 0xfc00  // fc00::/7 ULA（含 AWS EC2 IPv6 IMDS fd00:ec2::254）
        || (seg[0] & 0xffc0) == 0xfe80  // fe80::/10 link-local
        || (seg[0] & 0xffc0) == 0xfec0  // fec0::/10 deprecated site-local
        || (seg[0] & 0xff00) == 0xff00 // ff00::/8 multicast
}

/// 将 host 字符串解析为 IP 地址（剥离 IPv6 方括号/zone-id 并识别八进制/十六进制/整数 IPv4 变形）。
pub fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    let lower = host.trim().to_ascii_lowercase();
    let normalized = lower.trim_end_matches('.');
    let without_brackets = normalized
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(normalized);
    let host_no_zone = without_brackets
        .split('%')
        .next()
        .unwrap_or(without_brackets);
    if let Ok(ip) = host_no_zone.parse::<IpAddr>() {
        return Some(ip);
    }
    parse_nonstandard_ipv4(host_no_zone).map(IpAddr::V4)
}

/// 判定 IP 是否属于云元数据 / 链路本地 / 未指定地址（含阿里云/AWS IPv6 IMDS 与 IPv4 映射 IPv6）。
pub fn is_metadata_or_link_local_ip(ip: &IpAddr) -> bool {
    let is_meta_v4 = |v4: &Ipv4Addr| {
        v4.is_link_local()
            || v4.octets()[0] == 0
            || v4.is_broadcast()
            || v4.octets() == [100, 100, 100, 200] // 阿里云 IMDS
    };
    match ip {
        IpAddr::V4(v4) => is_meta_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_meta_v4(&v4);
            }
            if let Some(v4) = v6.to_ipv4() {
                return is_meta_v4(&v4);
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || (seg[0] & 0xffc0) == 0xfe80
                || seg == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] // AWS EC2 IPv6 IMDS
        }
    }
}

/// CGNAT / 共享地址空间(RFC 6598):100.64.0.0/10。
fn is_cgnat_v4(v4: &Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] >= 64 && o[1] <= 127)
}

/// IPv4 多播:224.0.0.0/4。
fn is_multicast_v4(v4: &Ipv4Addr) -> bool {
    v4.octets()[0] >= 224 && v4.octets()[0] <= 239
}

/// IPv4 保留段:240.0.0.0/4(包括 255.255.255.255 broadcast,但 std
/// 已经把 255.255.255.255 单独归到 `is_broadcast()`)。
fn is_reserved_v4(v4: &Ipv4Addr) -> bool {
    v4.octets()[0] >= 240
}

/// 剥除 URL 的 query string / fragment / userinfo,返回不含 secret 的安全形式。
///
/// 用于 `ToolOutput.metadata.url` 与 `web_search` 结果文本 —— 防止
/// PostToolUse hook 日志 / TUI transcript / LLM context 看到
/// `?token=eyJ...` / `#access_token=...` 这类敏感字段。用户级 password
/// (`user:pass@host`)也一并剥除:`Url::set_password(None)` 仅影响后续
/// to_string,不会反向暴露已存在的 password。
pub fn sanitize_url_for_metadata(url: &Url) -> String {
    let mut sanitized = url.clone();
    sanitized.set_query(None);
    sanitized.set_fragment(None);
    let _ = sanitized.set_username("");
    let _ = sanitized.set_password(None);
    sanitized.as_str().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_mapped_ipv6_uses_ipv4_rules() {
        for address in ["::ffff:127.0.0.1", "::ffff:10.1.2.3", "::ffff:192.168.1.2"] {
            assert!(is_blocked_ip(&address.parse().unwrap()), "{address}");
            assert!(is_blocked_host(&format!("[{address}]")), "{address}");
        }
        assert!(!is_blocked_ip(&"::ffff:8.8.8.8".parse().unwrap()));
    }

    // ── 字面量 / 大小写 ──────────────────────────────────────────────

    #[test]
    fn blocks_localhost_strings() {
        assert!(is_blocked_host("localhost"));
        assert!(is_blocked_host("LOCALHOST"));
        assert!(is_blocked_host("ip6-localhost"));
        assert!(is_blocked_host("ip6-loopback"));
    }

    // ── IPv4 范围 ──────────────────────────────────────────────────

    #[test]
    fn blocks_ipv4_ranges() {
        for ip in &[
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "10.255.255.255",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "192.168.255.255",
            "169.254.169.254", // AWS / GCP / Azure metadata
            "0.0.0.0",
            "255.255.255.255",
            "192.0.2.1",       // TEST-NET-1
            "198.51.100.1",    // TEST-NET-2
            "203.0.113.1",     // TEST-NET-3
            "100.64.0.1",      // CGNAT
            "100.127.255.255", // CGNAT 上界
            "224.0.0.1",       // IPv4 multicast
            "239.255.255.255", // IPv4 multicast 上界
            "240.0.0.1",       // IPv4 reserved
            "255.255.255.254", // IPv4 reserved
        ] {
            assert!(is_blocked_host(ip), "expected blocked: {ip}");
        }
    }

    #[test]
    fn allows_public_ipv4() {
        for ip in &[
            "8.8.8.8",
            "1.1.1.1",
            "9.9.9.9",
            "100.63.255.255",
            "100.128.0.0",
        ] {
            assert!(!is_blocked_host(ip), "expected allowed: {ip}");
        }
    }

    // ── IPv6 范围 ──────────────────────────────────────────────────

    #[test]
    fn blocks_ipv6_ranges() {
        for ip in &[
            "::1",
            "::",
            "[::1]",
            "[fe80::1]",
            "[fe80::1%eth0]", // 带 zone-id
            "[fc00::1]",
            "[fd00::1]",
            "[ff02::1]",
            "[ff00::1]",
        ] {
            assert!(is_blocked_host(ip), "expected blocked: {ip}");
        }
    }

    #[test]
    fn allows_public_ipv6() {
        for ip in &["[2606:4700:4700::1111]", "[2001:4860:4860::8888]"] {
            assert!(!is_blocked_host(ip), "expected allowed: {ip}");
        }
    }

    // ── 主机名判定 ───────────────────────────────────────────────────

    #[test]
    fn allows_hostname_names() {
        // hostname 字面量无法做 IP 比对,留给 v1.1 DNS 解析。
        assert!(!is_blocked_host("example.com"));
        assert!(!is_blocked_host("github.com"));
    }

    // ── metadata 用的 URL 脱敏 ─────────────────────────────────────

    #[test]
    fn sanitize_url_strips_query_and_fragment() {
        let url =
            Url::parse("https://api.example.com/data?token=eyJabc.sig&user=42#section").unwrap();
        assert_eq!(
            sanitize_url_for_metadata(&url),
            "https://api.example.com/data"
        );
    }

    #[test]
    fn sanitize_url_strips_userinfo() {
        let url = Url::parse("https://user:pass@api.example.com/").unwrap();
        assert_eq!(sanitize_url_for_metadata(&url), "https://api.example.com/");
    }

    #[test]
    fn sanitize_url_preserves_path_and_port() {
        let url = Url::parse("https://api.example.com:8443/v2/items/42").unwrap();
        assert_eq!(
            sanitize_url_for_metadata(&url),
            "https://api.example.com:8443/v2/items/42"
        );
    }
}
