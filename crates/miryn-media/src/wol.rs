use anyhow::{ensure, Context, Result};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::net::UdpSocket;

pub fn parse_mac_address(mac: &str) -> Result<[u8; 6]> {
    let mac = mac.trim().as_bytes();
    let stride = match mac.len() {
        12 => 2,
        17 if matches!(mac[2], b':' | b'-') => 3,
        _ => anyhow::bail!("MAC 地址应包含 6 组十六进制数字"),
    };
    let mut result = [0; 6];
    for (index, octet) in result.iter_mut().enumerate() {
        let offset = index * stride;
        let pair = &mac[offset..offset + 2];
        ensure!(
            pair.iter().all(u8::is_ascii_hexdigit),
            "MAC 地址含非十六进制字符"
        );
        *octet = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
        if stride == 3 && index < 5 {
            ensure!(mac[offset + 2] == mac[2], "MAC 地址分隔符不一致");
        }
    }
    Ok(result)
}

pub fn format_mac_address([a, b, c, d, e, f]: [u8; 6]) -> String {
    format!("{a:02X}:{b:02X}:{c:02X}:{d:02X}:{e:02X}:{f:02X}")
}

pub fn parse_broadcast_address(input: &str) -> Result<SocketAddrV4> {
    let input = input.trim();
    let addr = if let Ok(ip) = input.parse::<Ipv4Addr>() {
        SocketAddrV4::new(ip, 9)
    } else {
        input.parse().context("请输入 IPv4 地址或 IPv4:端口")?
    };
    ensure!(addr.port() != 0, "广播端口不能为 0");
    ensure!(
        !addr.ip().is_unspecified() && !addr.ip().is_multicast(),
        "无效的 IPv4 广播目标"
    );
    Ok(addr)
}

pub fn build_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for octet in packet[6..].as_chunks_mut::<6>().0 {
        octet.copy_from_slice(&mac);
    }
    packet
}

#[derive(Clone, Copy)]
pub struct LanInterface {
    pub ip: Ipv4Addr,
    pub broadcast: Ipv4Addr,
    pub mac: Option<[u8; 6]>,
    pub has_gateway: bool,
    netmask: u32,
}

impl LanInterface {
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.netmask == u32::from(self.ip) & self.netmask
    }

    fn new(ip: Ipv4Addr, netmask: u32, mac: Option<[u8; 6]>, has_gateway: bool) -> Option<Self> {
        if ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_link_local()
            || ip.is_multicast()
            || matches!(ip.octets(), [198, 18..=19, ..])
            || netmask == 0
            || netmask.leading_ones() >= 31
        {
            return None;
        }
        let broadcast = Ipv4Addr::from(u32::from(ip) | !netmask);
        Some(Self {
            ip,
            broadcast,
            mac,
            has_gateway,
            netmask,
        })
    }
}

#[cfg(not(target_os = "android"))]
fn is_zerotier_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("zerotier")
        || name.strip_prefix("zt").is_some_and(|suffix| {
            (8..=13).contains(&suffix.len())
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

#[cfg(not(any(target_os = "android", windows)))]
fn is_zerotier(interface: &netdev::Interface) -> bool {
    std::iter::once(interface.name.as_str())
        .chain(interface.friendly_name.as_deref())
        .chain(interface.description.as_deref())
        .any(is_zerotier_name)
}

#[cfg(not(any(target_os = "android", windows)))]
pub fn zerotier_interface_addresses() -> Vec<(std::net::IpAddr, u8)> {
    netdev::get_interfaces()
        .into_iter()
        .filter(|interface| interface.is_up() && is_zerotier(interface))
        .flat_map(|interface| {
            interface
                .ipv4
                .into_iter()
                .map(|address| {
                    (
                        address.addr().into(),
                        address.netmask().to_bits().count_ones() as u8,
                    )
                })
                .chain(interface.ipv6.into_iter().map(|address| {
                    (
                        address.addr().into(),
                        address.netmask().to_bits().count_ones() as u8,
                    )
                }))
        })
        .collect()
}

#[cfg(not(any(target_os = "android", windows)))]
pub fn local_lan_interfaces() -> Vec<LanInterface> {
    netdev::get_interfaces()
        .into_iter()
        .filter(|interface| {
            interface.is_up()
                && interface.is_broadcast()
                && !interface.is_tun()
                && !is_zerotier(interface)
        })
        .flat_map(|interface| {
            let mac = interface
                .mac_addr
                .map(|mac| mac.octets())
                .filter(|mac| *mac != [0; 6] && mac[0] & 1 == 0);
            let has_gateway = interface.gateway.is_some();
            interface.ipv4.into_iter().filter_map(move |address| {
                LanInterface::new(
                    address.addr(),
                    u32::from(address.netmask()),
                    mac,
                    has_gateway,
                )
            })
        })
        .collect()
}

#[cfg(windows)]
fn windows_adapter_addresses(
    adapter: &ipconfig::Adapter,
) -> impl Iterator<Item = (std::net::IpAddr, u8)> + '_ {
    use std::net::IpAddr;
    adapter.ip_addresses().iter().map(|&ip| {
        let prefix = adapter
            .prefixes()
            .iter()
            .filter_map(|&(network, prefix)| {
                let matches = match (ip, network) {
                    (IpAddr::V4(ip), IpAddr::V4(network)) if (1..=32).contains(&prefix) => {
                        (ip.to_bits() ^ network.to_bits()).leading_zeros() >= prefix
                    }
                    (IpAddr::V6(ip), IpAddr::V6(network)) if (1..=128).contains(&prefix) => {
                        (ip.to_bits() ^ network.to_bits()).leading_zeros() >= prefix
                    }
                    _ => false,
                };
                matches.then_some(prefix)
            })
            .min()
            .unwrap_or(if ip.is_ipv4() { 32 } else { 128 });
        (ip, prefix as u8)
    })
}

#[cfg(windows)]
fn windows_adapters() -> impl Iterator<Item = ipconfig::Adapter> {
    // Read adapter addresses and gateways without resolving the gateway MAC via ARP.
    ipconfig::get_adapters()
        .unwrap_or_default()
        .into_iter()
        .filter(|adapter| adapter.oper_status() == ipconfig::OperStatus::IfOperStatusUp)
}

#[cfg(windows)]
fn windows_zerotier(adapter: &ipconfig::Adapter) -> bool {
    [
        adapter.adapter_name(),
        adapter.friendly_name(),
        adapter.description(),
    ]
    .into_iter()
    .any(is_zerotier_name)
}

#[cfg(windows)]
pub fn zerotier_interface_addresses() -> Vec<(std::net::IpAddr, u8)> {
    windows_adapters()
        .filter(windows_zerotier)
        .flat_map(|adapter| windows_adapter_addresses(&adapter).collect::<Vec<_>>())
        .collect()
}

#[cfg(windows)]
pub fn local_lan_interfaces() -> Vec<LanInterface> {
    use std::net::IpAddr;
    let mut interfaces = Vec::new();
    for adapter in windows_adapters().filter(|adapter| {
        matches!(
            adapter.if_type(),
            ipconfig::IfType::EthernetCsmacd | ipconfig::IfType::Ieee80211
        ) && !windows_zerotier(adapter)
    }) {
        let mac = adapter
            .physical_address()
            .and_then(|mac| <[u8; 6]>::try_from(mac).ok())
            .filter(|mac| *mac != [0; 6] && mac[0] & 1 == 0);
        let has_gateway = !adapter.gateways().is_empty();
        interfaces.extend(
            windows_adapter_addresses(&adapter).filter_map(|(ip, prefix)| {
                let IpAddr::V4(ip) = ip else { return None };
                LanInterface::new(ip, u32::MAX << (32 - prefix), mac, has_gateway)
            }),
        );
    }
    interfaces
}

#[cfg(target_os = "android")]
pub fn local_lan_interfaces() -> Vec<LanInterface> {
    let mut head = std::ptr::null_mut::<libc::ifaddrs>();
    // SAFETY: The linked list and its addresses remain valid until freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut head) != 0 {
            return Vec::new();
        }
        let mut interfaces = Vec::new();
        let mut current = head;
        let flags = (libc::IFF_UP | libc::IFF_BROADCAST) as u32;
        while let Some(entry) = current.as_ref() {
            if entry.ifa_flags & flags == flags {
                if let (Some(addr), Some(mask)) =
                    (entry.ifa_addr.as_ref(), entry.ifa_netmask.as_ref())
                {
                    if i32::from(addr.sa_family) == libc::AF_INET
                        && i32::from(mask.sa_family) == libc::AF_INET
                    {
                        let addr = &*entry.ifa_addr.cast::<libc::sockaddr_in>();
                        let mask = &*entry.ifa_netmask.cast::<libc::sockaddr_in>();
                        let ip = Ipv4Addr::from(addr.sin_addr.s_addr.to_ne_bytes());
                        if let Some(interface) =
                            LanInterface::new(ip, u32::from_be(mask.sin_addr.s_addr), None, false)
                        {
                            interfaces.push(interface);
                        }
                    }
                }
            }
            current = entry.ifa_next;
        }
        libc::freeifaddrs(head);
        interfaces
    }
}

fn broadcast_targets(interfaces: &[LanInterface]) -> Vec<(Ipv4Addr, SocketAddrV4)> {
    let mut directed = interfaces
        .iter()
        .map(|interface| (interface.ip, SocketAddrV4::new(interface.broadcast, 9)))
        .collect::<Vec<_>>();
    directed.sort_unstable();
    directed.dedup();
    directed.extend([9, 7].map(|port| {
        (
            Ipv4Addr::UNSPECIFIED,
            SocketAddrV4::new(Ipv4Addr::BROADCAST, port),
        )
    }));
    directed
}

pub async fn send_wol_packet(mac: &str, broadcast_addr: Option<SocketAddr>) -> Result<()> {
    let packet = build_magic_packet(parse_mac_address(mac)?);
    let targets = match broadcast_addr {
        Some(SocketAddr::V4(addr)) => {
            let addr = parse_broadcast_address(&addr.to_string())?;
            vec![(Ipv4Addr::UNSPECIFIED, addr)]
        }
        Some(SocketAddr::V6(_)) => anyhow::bail!("局域网唤醒需要 IPv4 地址"),
        None => broadcast_targets(&local_lan_interfaces()),
    };
    let mut sockets: Vec<(UdpSocket, SocketAddrV4)> = Vec::with_capacity(targets.len());
    let mut last_error = None;
    for (source, target) in targets {
        match UdpSocket::bind((source, 0)).await.and_then(|socket| {
            socket.set_broadcast(true)?;
            Ok(socket)
        }) {
            Ok(socket) => sockets.push((socket, target)),
            Err(error) => last_error = Some(error),
        }
    }

    let mut sent = false;
    for round in 0..2 {
        if round != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for (socket, target) in &sockets {
            match socket.send_to(&packet, target).await {
                Ok(_) => sent = true,
                Err(error) => last_error = Some(error),
            }
        }
    }
    if sent {
        Ok(())
    } else {
        Err(last_error.unwrap_or_else(|| io::Error::other("没有可用的广播地址")))
            .context("发送局域网唤醒魔术包")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_supported_mac_formats_and_rejects_invalid_octets() {
        let expected = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
        for value in ["AA:BB:CC:DD:EE:FF", "aa-bb-cc-dd-ee-ff", " aabbccddeeff "] {
            assert_eq!(parse_mac_address(value).unwrap(), expected);
        }
        assert_eq!(format_mac_address(expected), "AA:BB:CC:DD:EE:FF");
        for value in [
            "AA:BB-CC:DD:EE:FF",
            "AABBCCDDEEF",
            "AA:BB:CC:DD:EE:ZZ",
            "中文地址",
        ] {
            assert!(parse_mac_address(value).is_err());
        }
    }

    #[test]
    fn addresses_use_default_port_and_actual_ipv4_subnet() {
        assert_eq!(parse_broadcast_address("192.168.1.255").unwrap().port(), 9);
        assert_eq!(
            parse_broadcast_address("192.168.1.255:7").unwrap().port(),
            7
        );
        for invalid in ["[::1]:9", "192.168.1.255:0", "0.0.0.0", "224.0.0.1"] {
            assert!(parse_broadcast_address(invalid).is_err());
        }
        let interface =
            LanInterface::new("10.21.31.4".parse().unwrap(), 0xffff_f000, None, false).unwrap();
        assert!(interface.contains("10.21.16.9".parse().unwrap()));
        assert!(!interface.contains("10.21.32.9".parse().unwrap()));
        assert_eq!(
            broadcast_targets(&[interface, interface]),
            [
                (interface.ip, "10.21.31.255:9".parse().unwrap()),
                (Ipv4Addr::UNSPECIFIED, "255.255.255.255:9".parse().unwrap()),
                (Ipv4Addr::UNSPECIFIED, "255.255.255.255:7".parse().unwrap()),
            ]
        );
        for ip in ["198.18.0.1", "198.19.1.1", "127.0.0.1", "169.254.1.1"] {
            assert!(LanInterface::new(ip.parse().unwrap(), 0xffff_ff00, None, false).is_none());
        }
    }
}
