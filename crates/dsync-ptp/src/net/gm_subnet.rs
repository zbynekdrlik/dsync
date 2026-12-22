//! dsync#226 — is the grandmaster on the subnet of the NIC PTP is joined on?
//!
//! strih-pp (28.11.2026, dstack #487) was pinned to its untagged LAN leg `enp5s0f1`
//! (10.77.8.202/23) while the leader 10.77.7.200 lives on the Dante VLAN 70. The group reached
//! the LAN leg only through switch flooding, which IGMP snooping without a querier dropped 260 s
//! after each report: a re-join every ~271 s, for days, and nothing named the cause.
//!
//! The decision is pure ([`on_subnet`], [`GmSubnetGuard`]); only [`ipv4_prefix_of`] asks the OS.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

/// How often the WARN is repeated while the grandmaster stays off the joined NIC's subnet.
pub const GM_SUBNET_WARN_EVERY: Duration = Duration::from_secs(60);

/// `other` lies inside `ip`/`prefix` (pure). A prefix of 0 matches everything; one above 32
/// is treated as 32.
pub fn on_subnet(ip: Ipv4Addr, prefix: u8, other: Ipv4Addr) -> bool {
    let prefix = prefix.min(32);
    if prefix == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - u32::from(prefix));
    (u32::from(ip) & mask) == (u32::from(other) & mask)
}

/// The prefix length of the host address `ip` (the NIC that carries it), from the OS listing
/// (`if_addrs`: `getifaddrs` on Linux, `GetAdaptersAddresses` on Windows). `None` when no NIC
/// carries it now or the listing fails.
pub fn ipv4_prefix_of(ip: Ipv4Addr) -> Option<u8> {
    let ifaces = match if_addrs::get_if_addrs() {
        Ok(ifaces) => ifaces,
        Err(e) => {
            log::warn!(
                "[NET] cannot list the interfaces for the subnet check: {}",
                e
            );
            return None;
        }
    };
    ifaces.iter().find_map(|iface| match &iface.addr {
        if_addrs::IfAddr::V4(v4) if v4.ip == ip => Some(v4.prefixlen),
        _ => None,
    })
}

/// The netmask of a prefix length (one above 32 is treated as 32).
pub fn netmask_of(prefix: u8) -> Ipv4Addr {
    let host_bits = 32 - u32::from(prefix.min(32));
    Ipv4Addr::from(u32::MAX.checked_shl(host_bits).unwrap_or(0))
}

/// What the joined NIC looks like for the check: its address and prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinedSubnet {
    pub ip: Ipv4Addr,
    pub prefix: u8,
}

/// The `/status.gm_on_pinned_subnet` value (pure): `None` unless the node is pinned, joined
/// with a known prefix, and has heard a grandmaster.
pub fn gm_on_pinned_subnet(
    pinned: bool,
    joined: Option<JoinedSubnet>,
    gm: Option<Ipv4Addr>,
) -> Option<bool> {
    if !pinned {
        return None;
    }
    let joined = joined?;
    Some(on_subnet(joined.ip, joined.prefix, gm?))
}

/// A log line the guard asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GmSubnetEvent {
    /// The grandmaster is off the subnet (the first edge, or the minute repeat; `repeat` counts
    /// the minute lines since the edge).
    Off { repeat: u32 },
    /// It is on the subnet again (or the check no longer applies) after an `Off`.
    Cleared,
}

/// Turns the per-iteration `gm_on_pinned_subnet` into log events: one WARN on the edge to
/// `Some(false)`, the WARN again every [`GM_SUBNET_WARN_EVERY`] while it holds, one INFO when it
/// ends. `None` (not pinned, nothing heard) ends an `Off` like `Some(true)`.
#[derive(Debug, Default)]
pub struct GmSubnetGuard {
    off_since_warn: Option<(Instant, u32)>,
}

impl GmSubnetGuard {
    pub fn observe(&mut self, now: Instant, on_subnet: Option<bool>) -> Option<GmSubnetEvent> {
        match (on_subnet, self.off_since_warn) {
            (Some(false), None) => {
                self.off_since_warn = Some((now, 0));
                Some(GmSubnetEvent::Off { repeat: 0 })
            }
            (Some(false), Some((last, n))) => {
                if now.saturating_duration_since(last) >= GM_SUBNET_WARN_EVERY {
                    self.off_since_warn = Some((now, n + 1));
                    Some(GmSubnetEvent::Off { repeat: n + 1 })
                } else {
                    None
                }
            }
            (_, Some(_)) => {
                self.off_since_warn = None;
                Some(GmSubnetEvent::Cleared)
            }
            (_, None) => None,
        }
    }
}

/// dsync#239 — every local IPv4 address with its prefix (the OS listing, `if_addrs`); loopback
/// left out. Empty when the listing fails (logged).
pub fn local_ipv4_nets() -> Vec<(Ipv4Addr, u8)> {
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => ifaces
            .iter()
            .filter_map(|iface| match &iface.addr {
                if_addrs::IfAddr::V4(v4) if !v4.ip.is_loopback() => Some((v4.ip, v4.prefixlen)),
                _ => None,
            })
            .collect(),
        Err(e) => {
            log::warn!(
                "[NET] cannot list the interfaces for the grandmaster subnet: {}",
                e
            );
            Vec::new()
        }
    }
}

/// dsync#239 — the local address to join PTP on instead of `joined`: the NIC whose subnet
/// contains the grandmaster `gm`, when `joined` is not on it. `None` when the joined NIC is on the
/// grandmaster's subnet, or no NIC is. Of several, the longest prefix wins, then the first listed;
/// a prefix of 0 says nothing about the grandmaster and is skipped.
pub fn nic_for_gm(gm: Ipv4Addr, joined: Ipv4Addr, nics: &[(Ipv4Addr, u8)]) -> Option<Ipv4Addr> {
    let on = |ip: Ipv4Addr, prefix: u8| prefix > 0 && on_subnet(ip, prefix, gm);
    if nics
        .iter()
        .any(|&(ip, prefix)| ip == joined && on(ip, prefix))
    {
        return None;
    }
    let mut best: Option<(Ipv4Addr, u8)> = None;
    for &(ip, prefix) in nics {
        let longer = match best {
            None => true,
            Some((_, p)) => prefix > p,
        };
        if ip != joined && on(ip, prefix) && longer {
            best = Some((ip, prefix));
        }
    }
    best.map(|(ip, _)| ip)
}

/// dsync#243 — the rig addresses PTP could be read on instead of `joined`: those on another
/// network than `joined`'s, each network once (its first address). Empty when `joined` is not
/// listed (its network is unknown).
pub fn other_networks(joined: Ipv4Addr, nics: &[(Ipv4Addr, u8)]) -> Vec<Ipv4Addr> {
    let Some(&home) = nics.iter().find(|(ip, _)| *ip == joined) else {
        return Vec::new();
    };
    let mut seen: Vec<(Ipv4Addr, u8)> = vec![home];
    for &(ip, prefix) in nics {
        if !seen
            .iter()
            .any(|&(s, p)| on_subnet(s, p, ip) || on_subnet(ip, prefix, s))
        {
            seen.push((ip, prefix));
        }
    }
    seen.into_iter().skip(1).map(|(ip, _)| ip).collect()
}

/// The WARN text (one place, so the log line and its test agree).
pub fn describe_off(iface: &str, joined: JoinedSubnet, gm: Ipv4Addr) -> String {
    format!(
        "[NET] the PTP grandmaster {} is NOT on the subnet of the pinned interface {} ({}/{}): \
         PTP reaches it only by flooding, which IGMP snooping can stop at any time -- pin the \
         NIC on the grandmaster's subnet (system.interface / --interface)",
        gm, iface, joined.ip, joined.prefix
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn strih_pp_lan_leg_does_not_contain_the_vlan_70_leader_226() {
        assert!(!on_subnet(ip("10.77.8.202"), 23, ip("10.77.7.200")));
        assert!(on_subnet(ip("10.77.8.202"), 23, ip("10.77.9.184")));
    }

    #[test]
    fn the_vlan_70_leg_contains_the_leader_226() {
        assert!(on_subnet(ip("10.77.7.202"), 24, ip("10.77.7.200")));
        assert!(!on_subnet(ip("10.77.7.202"), 24, ip("10.77.8.200")));
    }

    #[test]
    fn prefix_edges_226() {
        assert!(on_subnet(ip("10.0.0.1"), 0, ip("192.168.1.1")));
        assert!(on_subnet(ip("10.0.0.1"), 32, ip("10.0.0.1")));
        assert!(!on_subnet(ip("10.0.0.1"), 32, ip("10.0.0.2")));
        assert!(!on_subnet(ip("10.0.0.1"), 40, ip("10.0.0.2")));
        assert_eq!(netmask_of(23), ip("255.255.254.0"));
        assert_eq!(netmask_of(32), ip("255.255.255.255"));
        assert_eq!(netmask_of(0), ip("0.0.0.0"));
    }

    #[test]
    fn the_status_value_needs_a_pin_a_join_and_a_grandmaster_226() {
        let joined = Some(JoinedSubnet {
            ip: ip("10.77.8.202"),
            prefix: 23,
        });
        let gm = Some(ip("10.77.7.200"));
        assert_eq!(gm_on_pinned_subnet(true, joined, gm), Some(false));
        assert_eq!(gm_on_pinned_subnet(false, joined, gm), None);
        assert_eq!(gm_on_pinned_subnet(true, None, gm), None);
        assert_eq!(gm_on_pinned_subnet(true, joined, None), None);
        assert_eq!(
            gm_on_pinned_subnet(true, joined, Some(ip("10.77.9.1"))),
            Some(true)
        );
    }

    #[test]
    fn the_guard_warns_on_the_edge_every_minute_and_clears_once_226() {
        let t0 = Instant::now();
        let mut g = GmSubnetGuard::default();
        assert_eq!(g.observe(t0, Some(true)), None);
        assert_eq!(
            g.observe(t0, Some(false)),
            Some(GmSubnetEvent::Off { repeat: 0 })
        );
        assert_eq!(g.observe(t0 + Duration::from_secs(59), Some(false)), None);
        assert_eq!(
            g.observe(t0 + Duration::from_secs(60), Some(false)),
            Some(GmSubnetEvent::Off { repeat: 1 })
        );
        assert_eq!(g.observe(t0 + Duration::from_secs(61), Some(false)), None);
        assert_eq!(
            g.observe(t0 + Duration::from_secs(62), Some(true)),
            Some(GmSubnetEvent::Cleared)
        );
        assert_eq!(g.observe(t0 + Duration::from_secs(63), Some(true)), None);
        // `None` (the check no longer applies) also ends an Off.
        assert_eq!(
            g.observe(t0 + Duration::from_secs(64), Some(false)),
            Some(GmSubnetEvent::Off { repeat: 0 })
        );
        assert_eq!(
            g.observe(t0 + Duration::from_secs(65), None),
            Some(GmSubnetEvent::Cleared)
        );
        assert_eq!(g.observe(t0 + Duration::from_secs(66), None), None);
    }

    #[test]
    fn the_warn_names_the_nic_its_subnet_and_the_grandmaster_226() {
        let text = describe_off(
            "enp5s0f1",
            JoinedSubnet {
                ip: ip("10.77.8.202"),
                prefix: 23,
            },
            ip("10.77.7.200"),
        );
        assert!(text.contains("10.77.7.200"));
        assert!(text.contains("enp5s0f1 (10.77.8.202/23)"));
        assert!(text.contains("system.interface"));
    }

    #[test]
    fn the_nic_on_the_grandmasters_subnet_is_chosen_239() {
        // songs-snv, layout A: LAN untagged 10.77.9.26/23, Dante VLAN 70 10.77.7.26/24.
        let nics = [(ip("10.77.9.26"), 23), (ip("10.77.7.26"), 24)];
        let gm = ip("10.77.7.104");
        assert_eq!(
            nic_for_gm(gm, ip("10.77.9.26"), &nics),
            Some(ip("10.77.7.26"))
        );
        assert_eq!(
            nic_for_gm(gm, ip("10.77.7.26"), &nics),
            None,
            "already on the grandmaster's subnet"
        );
    }

    #[test]
    fn no_nic_on_the_grandmasters_subnet_keeps_the_join_239() {
        let nics = [(ip("10.77.9.26"), 23), (ip("100.101.72.101"), 32)];
        assert_eq!(nic_for_gm(ip("10.77.7.104"), ip("10.77.9.26"), &nics), None);
    }

    #[test]
    fn the_longest_prefix_wins_and_a_zero_prefix_says_nothing_239() {
        let nics = [
            (ip("10.0.0.5"), 8),
            (ip("192.168.1.2"), 0),
            (ip("10.77.7.26"), 24),
            (ip("10.77.7.27"), 24),
        ];
        assert_eq!(
            nic_for_gm(ip("10.77.7.104"), ip("192.168.1.2"), &nics),
            Some(ip("10.77.7.26")),
            "the /24 beats the /8; of two /24s the first; the /0 joined NIC is not 'on' it"
        );
    }

    #[test]
    fn the_local_listing_has_no_loopback_239() {
        assert!(local_ipv4_nets().iter().all(|(ip, _)| !ip.is_loopback()));
    }

    #[test]
    fn the_loopback_prefix_is_read_from_the_host_226() {
        assert_eq!(ipv4_prefix_of(Ipv4Addr::LOCALHOST), Some(8));
        assert_eq!(ipv4_prefix_of(ip("203.0.113.254")), None);
    }
}

/// dsync#243 — the OS's own prefix is the reference: if-addrs 0.10 read 10.77.9.26/23 as /32 on
/// Windows (it compared one bit too many), so a PC on a /23 LAN saw its grandmaster off-subnet.
#[cfg(all(test, windows))]
mod windows_prefix_tests {
    use super::local_ipv4_nets;

    #[test]
    fn every_listed_prefix_is_the_one_windows_reports_243() {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Get-NetIPAddress -AddressFamily IPv4 -AddressState Preferred | \
                 ForEach-Object { \"$($_.IPAddress)/$($_.PrefixLength)\" }",
            ])
            .output()
            .expect("powershell runs");
        let os = String::from_utf8_lossy(&out.stdout).into_owned();
        let nets = local_ipv4_nets();
        assert!(!nets.is_empty(), "this PC has an IPv4 address");
        for (ip, prefix) in nets {
            let want = format!("{ip}/{prefix}");
            assert!(
                os.lines().any(|l| l.trim() == want),
                "{want} is not what Windows reports:\n{os}"
            );
        }
    }
}
