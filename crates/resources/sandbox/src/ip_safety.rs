//! 跨 crate 复用的出站 IP / 主机名 SSRF 判定原语（零外部依赖）。
//!
//! 集中维护于 `zhuye_sandbox`（无内部 crate 依赖），供 `egress_proxy` 与上层
//! `zhuye_tools::builtins::web::url_safety`、`mcp`、`plugin`、`wasm` 复用，
//! 消除多份不同步的黑名单实现。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// SSRF 防护：对 host 字符串做内网 / 回环 / 保留 / 多播黑名单校验。
///
/// `url::Url::host_str()` 对 IPv6 字面量可能带方括号及 zone-id（如 `[fe80::1%eth0]`），
/// 本函数统一剥离后再做标准 IP 解析与非标准进制 IPv4 变形识别。
/// 普通域名恒返回 `false`，域名解析后的 IP 校验由调用方在 DNS 解析后逐一过 [`is_blocked_ip`]。
pub fn is_blocked_host(host: &str) -> bool {
    if is_blocked_hostname(host) {
        return true;
    }
    if let Some(ip) = parse_ip_literal(host) {
        return is_blocked_ip(&ip);
    }
    false
}

/// 仅对主机名字面量做受禁名称判定（不尝试按 IP 解析）。
pub fn is_blocked_hostname(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains('\\') {
        return true;
    }
    let normalized = lower.trim_end_matches('.');
    matches!(
        normalized,
        "localhost" | "ip6-localhost" | "ip6-loopback" | "0.0.0.0" | "::"
    ) || normalized.ends_with(".localhost")
}

/// 将 host 字符串解析为 IP 地址（剥离 IPv6 方括号 / zone-id 并识别八进制 / 十六进制 / 单整数 IPv4 变形）。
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

/// 解析非标准进制 / 段数的 IPv4 字面量（十进制单整数 / 十六进制 / 八进制分段），防止绕过标准解析。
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

/// 判定 IP 是否命中内网 / 回环 / 链路本地 / 未指定 / 保留 / 多播 / 过渡地址段。
pub fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

/// 判定 IPv4 地址是否命中受禁段。
pub fn is_blocked_v4(v4: &Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()             // 127.0.0.0/8
        || v4.is_private()       // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local()    // 169.254/16（含 AWS/GCP/Azure metadata）
        || o[0] == 0             // 0.0.0.0/8（Linux 上可路由至本机回环）
        || v4.is_broadcast()     // 255.255.255.255
        || v4.is_documentation() // 192.0.2/24, 198.51.100/24, 203.0.113/24
        || (o[0] == 100 && (64..=127).contains(&o[1])) // 100.64.0.0/10（CGNAT，含阿里云 100.100.100.200）
        || (224..=239).contains(&o[0]) // 224.0.0.0/4（多播）
        || o[0] >= 240 // 240.0.0.0/4（保留段）
}

/// 提取 NAT64 well-known 前缀 `64:ff9b::/96` 中嵌入的 IPv4 地址。
fn extract_nat64_well_known_v4(v6: &Ipv6Addr) -> Option<Ipv4Addr> {
    let seg = v6.segments();
    (seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0)
        .then(|| {
            Ipv4Addr::new(
                (seg[6] >> 8) as u8,
                seg[6] as u8,
                (seg[7] >> 8) as u8,
                seg[7] as u8,
            )
        })
}

/// 判定 IPv6 地址是否命中受禁段（含 IPv4 映射、NAT64、6to4、Teredo 过渡协议）。
pub fn is_blocked_v6(v6: &Ipv6Addr) -> bool {
    let seg = v6.segments();
    // 修复原因/依据：IPv4 映射地址与过渡协议地址可连接 IPv4 内网，必须拆解或整段阻断。
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_v4(&v4);
    }
    if let Some(v4) = v6.to_ipv4() {
        return is_blocked_v4(&v4);
    }
    if extract_nat64_well_known_v4(v6).is_some()
        || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0x0001)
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

/// 判定 IP 是否属于云元数据 / 链路本地 / 未指定地址（含阿里云/AWS IPv6 IMDS、IPv4 映射与 NAT64 `64:ff9b::/96`）。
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
            // 修复原因/依据：NAT64 well-known 前缀 64:ff9b::/96 末 32 位编码 IPv4 地址，
            // 仅查 to_ipv4_mapped/to_ipv4 会漏检 64:ff9b::169.254.169.254 与 64:ff9b::100.100.100.200。
            if let Some(v4) = extract_nat64_well_known_v4(v6) {
                return is_meta_v4(&v4);
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || (seg[0] & 0xffc0) == 0xfe80
                || seg == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] // AWS EC2 IPv6 IMDS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_check_catches_nat64_embedded_imds_and_link_local() {
        for addr in [
            "64:ff9b::169.254.169.254",
            "64:ff9b::100.100.100.200",
            "64:ff9b::0.0.0.0",
            "64:ff9b::255.255.255.255",
            "::ffff:169.254.169.254",
            "fd00:ec2::254",
            "fe80::1",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(
                is_metadata_or_link_local_ip(&ip),
                "应拦截元数据地址: {addr}"
            );
            assert!(is_blocked_ip(&ip), "受禁列表也应拦截: {addr}");
        }
        // 非元数据 NAT64 仍会被 is_blocked_ip 整段拒绝，但 metadata 判定仅针对元数据/链路本地段。
        let nat64_pub: IpAddr = "64:ff9b::8.8.8.8".parse().unwrap();
        assert!(!is_metadata_or_link_local_ip(&nat64_pub));
        assert!(is_blocked_ip(&nat64_pub));
    }

    #[test]
    fn nonstandard_ipv4_and_hostnames_are_blocked() {
        assert!(is_blocked_host("0177.0.0.1"));
        assert!(is_blocked_host("0x7f000001"));
        assert!(is_blocked_host("2130706433"));
        assert!(is_blocked_host("sub.localhost."));
        assert!(!is_blocked_host("example.com"));
        assert!(!is_blocked_host("8.8.8.8"));
    }
}
