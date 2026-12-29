// SPDX-License-Identifier: GPL-3.0-or-later
//! Where an address is: who may give a name an address can have it lead
//! anywhere, also to this computer.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// On the internet.
    Public,
    /// In the user's own network.
    Private,
    /// One of this computer's addresses there.
    Mine,
    /// This computer itself, its nearest neighbours, and where clouds give
    /// their machines keys. No list lets these in.
    Never,
}

/// Where `ip` is. Whether it is this computer's own is for [`is_mine`].
pub fn place(ip: IpAddr) -> Place {
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => v6(ip),
    }
}

fn v4(ip: Ipv4Addr) -> Place {
    /// Alibaba Cloud, Azure and Oracle Cloud.
    const CLOUDS: [Ipv4Addr; 3] = [
        Ipv4Addr::new(100, 100, 100, 200),
        Ipv4Addr::new(168, 63, 129, 16),
        Ipv4Addr::new(192, 0, 0, 192),
    ];
    let [a, b, ..] = ip.octets();
    if a == 0
        || a >= 240
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || CLOUDS.contains(&ip)
    {
        return Place::Never;
    }
    // 100.64/10 is behind a provider's or a VPN's own translation. 198.18/15
    // is not here: some VPNs answer every name with it.
    if ip.is_private() || a == 100 && (64..128).contains(&b) {
        return Place::Private;
    }
    Place::Public
}

fn v6(ip: Ipv6Addr) -> Place {
    if ip.is_loopback() || ip.is_unspecified() {
        return Place::Never;
    }
    if let Some(ip) = inside(ip) {
        return v4(ip);
    }
    /// Where Amazon's, Google's, Oracle's, Scaleway's, Akamai's and Alibaba's
    /// clouds have it, as sandbox-runtime 0.0.84 lists them.
    const CLOUDS: [Ipv6Addr; 5] = [
        Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),
        Ipv6Addr::new(0xfd00, 0xc1, 0, 0, 0, 0, 0xa9fe, 0xa9fe),
        Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42),
        Ipv6Addr::new(0xfd00, 0xa9fe, 0xa9fe, 0, 0, 0, 0, 1),
        Ipv6Addr::new(0xfd00, 0x100, 0, 0, 0, 0, 0x100, 0x200),
    ];
    let [a, b, ..] = ip.segments();
    let amazon = (a, b) == (0xfd00, 0xec2);
    if ip.is_unicast_link_local() || ip.is_multicast() || amazon || CLOUDS.contains(&ip) {
        return Place::Never;
    }
    // fec0::/10 was that once.
    if ip.is_unique_local() || a & 0xffc0 == 0xfec0 {
        return Place::Private;
    }
    Place::Public
}

/// The IPv4 address that an IPv6 one leads to: written as one (`::ffff:…` and
/// `::…`), through NAT64 or through 6to4.
fn inside(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = ip.segments();
    let of = |hi: u16, lo: u16| {
        let ([a, b], [c, d]) = (hi.to_be_bytes(), lo.to_be_bytes());
        Some(Ipv4Addr::new(a, b, c, d))
    };
    match s {
        [0, 0, 0, 0, 0, 0 | 0xffff, hi, lo] | [0, 0, 0, 0, 0xffff, 0, hi, lo] => of(hi, lo),
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => of(hi, lo),
        // A provider's own (RFC 8215).
        [0x64, 0xff9b, 1, _, _, _, hi, lo] => of(hi, lo),
        [0x2002, hi, lo, ..] => of(hi, lo),
        _ => None,
    }
}

/// Whether `ip` is one of this computer's addresses: a socket can only be at
/// such a one. Nothing is sent.
pub fn is_mine(ip: IpAddr) -> bool {
    let IpAddr::V6(v6) = ip else {
        return UdpSocket::bind((ip, 0)).is_ok() && !anywhere(ip);
    };
    match inside(v6) {
        Some(v4) => is_mine(v4.into()),
        None => UdpSocket::bind((ip, 0)).is_ok() && !anywhere(ip),
    }
}

/// Whether this system lets a socket be at any address (`ip_nonlocal_bind`,
/// for servers that take over from each other). Then nobody can tell this way.
fn anywhere(ip: IpAddr) -> bool {
    let of = if ip.is_ipv4() { "ipv4" } else { "ipv6" };
    let file = format!("/proc/sys/net/{of}/ip_nonlocal_bind");
    cfg!(target_os = "linux") && std::fs::read_to_string(file).is_ok_and(|t| t.trim() == "1")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> Place {
        place(text.parse().unwrap_or_else(|_| panic!("{text}")))
    }

    #[test]
    fn every_way_to_write_this_computer_is_never() {
        for text in [
            "127.0.0.1",
            "127.255.0.9",
            "0.0.0.0",
            "0.1.2.3",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:0.0.0.0",
            "::127.0.0.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::7f00:1",
            "2002:7f00:1::",
            "2002:7f00:1:5::9",
        ] {
            assert_eq!(at(text), Place::Never, "{text}");
        }
    }

    #[test]
    fn keys_of_clouds_and_neighbours_are_never() {
        for text in [
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "fe80::1",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
            "240.0.0.1",
            "fd00:ec2::254",
            "fd00:ec2::23",
            "fd20:ce::254",
            "100.100.100.200",
            "168.63.129.16",
            "192.0.0.192",
        ] {
            assert_eq!(at(text), Place::Never, "{text}");
        }
    }

    #[test]
    fn the_users_own_network_is_told_from_the_internet() {
        for text in [
            "10.0.0.5",
            "172.16.0.1",
            "172.31.255.1",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.0.1",
            "fc00::1",
            "fd12:3456::1",
            "fec0::1",
            "::ffff:10.0.0.5",
            "64:ff9b::10.0.0.5",
            "2002:a00:5::1",
        ] {
            assert_eq!(at(text), Place::Private, "{text}");
        }
        for text in [
            "1.1.1.1",
            "172.32.0.1",
            "100.63.0.1",
            "100.128.0.1",
            "198.18.0.7",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert_eq!(at(text), Place::Public, "{text}");
        }
    }

    #[test]
    fn this_computers_addresses_are_known() {
        let ip = |t: &str| t.parse::<IpAddr>().expect("an address");
        if anywhere(ip("127.0.0.1")) {
            assert!(!is_mine(ip("127.0.0.1")));
            return;
        }
        assert!(is_mine(ip("127.0.0.1")));
        assert!(is_mine(ip("::ffff:127.0.0.1")));
        assert!(is_mine(ip("64:ff9b::127.0.0.1")));
        // For documents only.
        assert!(!is_mine(ip("192.0.2.77")));
        assert!(!is_mine(ip("2001:db8::77")));
    }
}
