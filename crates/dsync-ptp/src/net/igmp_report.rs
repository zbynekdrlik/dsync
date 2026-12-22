//! dsync#235 — the IGMP membership report for the PTP group, sent by ourselves.
//!
//! The kernel keeps ONE membership per interface and group, with a user count, and reports it only
//! when the count goes 0 to 1. While a second program holds the group (an application's in-process
//! follower beside the dsync service) our own leave and join never reach 0, so no report goes out:
//! without a querier the switch ages the port out and PTP stops for every program on it. The
//! report sent here is the one the kernel sends at a join, on the interface joined.
//!
//! A raw socket needs root / administrator: the service has it. An unprivileged application does
//! not, and keeps the plain leave and join; one privileged reporter on the interface is enough.

use super::PTP_GROUP;
use socket2::{Domain, Protocol, Socket, Type};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, Ordering};

/// Where every IGMPv3 report goes (RFC 3376 §4.2.14).
const IGMPV3_ROUTERS: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 22);

/// The IP Router Alert option every IGMP message carries (RFC 2113).
const ROUTER_ALERT: [u8; 4] = [0x94, 0x04, 0x00, 0x00];

/// The IGMPv3 report of one group record: CHANGE_TO_EXCLUDE with no sources, "everything sent to
/// `group`", as at a plain join (RFC 3376 §4.2).
pub fn membership_report(group: Ipv4Addr) -> [u8; 16] {
    let mut m = [0u8; 16];
    m[0] = 0x22; // Version 3 Membership Report
    m[7] = 1; // one group record
    m[8] = 4; // CHANGE_TO_EXCLUDE_MODE, no auxiliary data, no sources
    m[12..].copy_from_slice(&group.octets());
    let mut sum: u32 = m
        .chunks_exact(2)
        .map(|w| u32::from(u16::from_be_bytes([w[0], w[1]])))
        .sum();
    while sum > 0xffff {
        sum = (sum >> 16) + (sum & 0xffff);
    }
    m[2..4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    m
}

/// The raw IGMP socket: the one step that needs root / administrator.
fn raw_igmp_socket() -> std::io::Result<Socket> {
    Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::from(2)))
}

/// Send the PTP group's report through `socket` on the interface that carries `interface_ip`.
fn send_report(socket: &Socket, interface_ip: Ipv4Addr) -> std::io::Result<()> {
    socket.bind(&SocketAddrV4::new(interface_ip, 0).into())?;
    socket.set_multicast_if_v4(&interface_ip)?;
    socket.set_multicast_ttl_v4(1)?;
    // Internetwork Control, as the kernel marks its own IGMP (Windows sets no TOS here).
    #[cfg(unix)]
    socket.set_tos(0xc0)?;
    set_router_alert(socket)?;
    let to = SocketAddrV4::new(IGMPV3_ROUTERS, 0);
    socket.send_to(&membership_report(PTP_GROUP), &to.into())?;
    Ok(())
}

#[cfg(unix)]
fn set_router_alert(socket: &Socket) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: the pointer and the length describe ROUTER_ALERT, which outlives the call.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_OPTIONS,
            ROUTER_ALERT.as_ptr().cast(),
            ROUTER_ALERT.len() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn set_router_alert(socket: &Socket) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{setsockopt, IPPROTO_IP, IP_OPTIONS, SOCKET};
    let raw = SOCKET(socket.as_raw_socket() as usize);
    // SAFETY: a live socket; the slice carries its own length.
    if unsafe { setsockopt(raw, IPPROTO_IP.0, IP_OPTIONS, Some(&ROUTER_ALERT)) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Send the PTP group's report after a join, a refresh or a re-join, best effort: the membership
/// itself is made, so a failure here must not make the caller leave and join again (its 5 s retry
/// would cost a healthy box a Sync each time). The next refresh sends the next report.
pub fn report_membership(interface_ip: Ipv4Addr) {
    static LOG: ReportLog = ReportLog::new();
    let outcome = match raw_igmp_socket() {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Outcome::NoRight,
        Err(e) => Outcome::Failed(e),
        Ok(socket) => match send_report(&socket, interface_ip) {
            Ok(()) => Outcome::Sent,
            // A firewall that drops the packet also answers "permission denied": a failure.
            Err(e) => Outcome::Failed(e),
        },
    };
    match LOG.level(&outcome) {
        Some(level) => log::log!(
            level,
            "[NET] the PTP group's IGMP report on {interface_ip}: {outcome}"
        ),
        None => log::debug!("[NET] the PTP group's IGMP report on {interface_ip}: {outcome}"),
    }
}

enum Outcome {
    Sent,
    /// No right to a raw socket: an ordinary application, not the service.
    NoRight,
    Failed(std::io::Error),
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Sent => write!(f, "sent"),
            Outcome::NoRight => write!(
                f,
                "not sent, no right to a raw socket: while a second program holds the group here, \
                 one of them has to run as root / administrator (the dsync service does)"
            ),
            Outcome::Failed(e) => write!(f, "not sent: {e} (tried again at the next refresh)"),
        }
    }
}

/// What is said once: the missing right (INFO), the first failure of a streak (WARN) and its end.
struct ReportLog {
    no_right_told: AtomicBool,
    failing: AtomicBool,
}

impl ReportLog {
    const fn new() -> Self {
        ReportLog {
            no_right_told: AtomicBool::new(false),
            failing: AtomicBool::new(false),
        }
    }

    /// The level to say `outcome` at, `None` when it was already said.
    fn level(&self, outcome: &Outcome) -> Option<log::Level> {
        let first = |told: &AtomicBool| !told.swap(true, Ordering::Relaxed);
        match outcome {
            Outcome::NoRight => first(&self.no_right_told).then_some(log::Level::Info),
            Outcome::Failed(_) => first(&self.failing).then_some(log::Level::Warn),
            Outcome::Sent => self
                .failing
                .swap(false, Ordering::Relaxed)
                .then_some(log::Level::Info),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes Linux itself sends at a join of 224.0.1.129.
    #[test]
    fn the_report_is_the_one_the_kernel_sends_at_a_join_235() {
        assert_eq!(
            membership_report(PTP_GROUP),
            [0x22, 0, 0xf8, 0x7c, 0, 0, 0, 1, 4, 0, 0, 0, 224, 0, 1, 129]
        );
    }

    /// The real socket calls, on Windows only: its CI runner is an administrator. Unprivileged
    /// Linux stops at the raw socket, so there the send is proven by hand in a network namespace
    /// (`.claude/rules/ptp-liveness-rejoin.md`), not by a test.
    #[cfg(windows)]
    #[test]
    fn an_administrator_sends_the_report_235() {
        let (_, ip) = crate::net::get_default_interface().expect("an interface");
        let socket = raw_igmp_socket().expect("an administrator opens a raw socket");
        send_report(&socket, ip).expect("sent");
    }

    #[test]
    fn a_missing_right_is_told_once_and_a_failure_once_per_streak_235() {
        use log::Level::{Info, Warn};
        let log = ReportLog::new();
        let failed = || Outcome::Failed(std::io::Error::from(ErrorKind::PermissionDenied));
        assert_eq!(log.level(&Outcome::Sent), None);
        assert_eq!(log.level(&Outcome::NoRight), Some(Info));
        assert_eq!(log.level(&Outcome::NoRight), None);
        assert_eq!(log.level(&failed()), Some(Warn), "a firewall's refusal");
        assert_eq!(log.level(&failed()), None);
        assert_eq!(log.level(&Outcome::Sent), Some(Info), "it works again");
        assert_eq!(log.level(&failed()), Some(Warn));
    }
}
