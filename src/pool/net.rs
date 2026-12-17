//! Private-network address rules for account-free LAN compute pooling (ADR 0016).
//!
//! Both the coordinator and every worker fail closed on public IP addresses so
//! model weights and in-flight activations never leave the user's private LAN,
//! Tailscale mesh, or loopback interface.

use anyhow::{anyhow, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

/// True when `ip` belongs to a private LAN (RFC1918 / IPv6 ULA / link-local),
/// Tailscale CGNAT/ULA, or loopback. Publicly routable, unspecified (`0.0.0.0`,
/// `::`), multicast, and broadcast addresses are all refused.
pub fn is_allowed_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_allowed_lan_v4(v4),
        IpAddr::V6(v6) => is_allowed_lan_v6(v6),
    }
}

fn is_allowed_lan_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    // Loopback: 127.0.0.0/8
    if v4.is_loopback() {
        return true;
    }
    // RFC1918: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
    if v4.is_private() {
        return true;
    }
    // Link-local: 169.254.0.0/16
    if v4.is_link_local() {
        return true;
    }
    // Tailscale CGNAT: 100.64.0.0/10
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

fn is_allowed_lan_v6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_allowed_lan_v4(v4);
    }
    if v6.is_loopback() {
        return true;
    }
    let seg = v6.segments();
    // Unique local (fc00::/7), which includes Tailscale fd7a:115c:a1e0::/48.
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-local (fe80::/10)
    (seg[0] & 0xffc0) == 0xfe80
}

/// Parse an `ip:port` (or `[ipv6]:port`) endpoint and verify it is on a private
/// LAN, Tailscale, or loopback address with a non-zero port.
pub fn parse_lan_endpoint(raw: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = raw
        .trim()
        .parse()
        .map_err(|_| anyhow!("Endpoint '{}' must be a valid ip:port address", raw.trim()))?;
    if addr.port() == 0 {
        return Err(anyhow!(
            "Endpoint '{}' must specify a non-zero port",
            raw.trim()
        ));
    }
    if !is_allowed_lan_ip(addr.ip()) {
        return Err(anyhow!(
            "Endpoint '{}' is outside private LAN / Tailscale / loopback ranges and was refused",
            addr.ip()
        ));
    }
    Ok(addr)
}

/// Best-effort discovery of this machine's local private IP on the exact
/// interface that routes to `peer_addr` (for example the coordinator's LAN IP),
/// avoiding virtual Hyper-V, WSL, or Docker bridge adapters on multi-homed hosts.
/// Falls back to [`detect_lan_ip`] when `peer_addr` cannot be probed.
pub fn detect_lan_ip_for_peer(peer_addr: &str) -> IpAddr {
    if let Ok(peer) = peer_addr.trim().parse::<SocketAddr>() {
        let bind_unspecified = if peer.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        };
        if let Ok(sock) = UdpSocket::bind(bind_unspecified) {
            if sock.connect(peer).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    let ip = local.ip();
                    if is_allowed_lan_ip(ip) && (!ip.is_loopback() || peer.ip().is_loopback()) {
                        return ip;
                    }
                }
            }
        }
    }
    detect_lan_ip()
}

/// Best-effort discovery of this machine's primary private LAN IPv4 address
/// without sending any packet. Falls back to `127.0.0.1` when no private LAN
/// route is available.
pub fn detect_lan_ip() -> IpAddr {
    for probe in ["10.255.255.1:80", "192.168.0.1:80", "1.1.1.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    if is_allowed_lan_ip(local.ip()) && !local.ip().is_loopback() {
                        return local.ip();
                    }
                }
            }
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_private_lan_tailscale_and_loopback_ips() {
        for addr in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.10.2",
            "172.31.255.254",
            "192.168.1.42",
            "169.254.1.9",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fd7a:115c:a1e0::1",
            "fc00::1",
            "fe80::1",
            "::ffff:192.168.1.10",
            "::ffff:100.64.0.9",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_allowed_lan_ip(ip), "expected {addr} to be allowed");
        }
    }

    #[test]
    fn refuses_public_unspecified_and_multicast_ips() {
        for addr in [
            "0.0.0.0",
            "8.8.8.8",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.0.1",
            "172.32.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "2001:4860:4860::8888",
            "ff02::1",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(!is_allowed_lan_ip(ip), "expected {addr} to be refused");
        }
    }

    #[test]
    fn parse_lan_endpoint_validates_syntax_port_and_range() {
        assert_eq!(
            parse_lan_endpoint("192.168.1.20:50052").unwrap(),
            "192.168.1.20:50052".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_lan_endpoint(" [fd7a:115c:a1e0::2]:50052 ").unwrap(),
            "[fd7a:115c:a1e0::2]:50052".parse::<SocketAddr>().unwrap()
        );
        assert!(parse_lan_endpoint("not-an-addr").is_err());
        assert!(parse_lan_endpoint("192.168.1.20:0").is_err());
        assert!(parse_lan_endpoint("8.8.8.8:50052").is_err());
    }

    #[test]
    fn detect_lan_ip_always_returns_an_allowed_ip() {
        assert!(is_allowed_lan_ip(detect_lan_ip()));
        assert_eq!(
            detect_lan_ip_for_peer("127.0.0.1:50055"),
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert!(is_allowed_lan_ip(detect_lan_ip_for_peer("not-a-peer")));
    }
}
