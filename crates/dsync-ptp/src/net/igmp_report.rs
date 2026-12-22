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
use anyhow::{Context, Result};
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

/// Send the PTP group's report on the interface that carries `interface_ip`.
pub fn send_report(interface_ip: Ipv4Addr) -> std::io::Result<()> {
    let socket = Socket::new(Domain::IPV4, Type::RAW, Some(Protocol::from(2)))?;
    socket.bind(&SocketAddrV4::new(interface_ip, 0).into())?;
    socket.set_multicast_if_v4(&interface_ip)?;
    socket.set_multicast_ttl_v4(1)?;
    // Internetwork Control, as the kernel marks its own IGMP (Windows sets no TOS here).
    #[cfg(unix)]
    socket.set_tos(0xc0)?;
    set_router_alert(&socket)?;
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

/// [`send_report`] after a refresh or a re-join. A program without the right to a raw socket goes
/// on without it (told once per process); any other failure is the caller's.
pub fn report_membership(interface_ip: Ipv4Addr) -> Result<()> {
    static TOLD: AtomicBool = AtomicBool::new(false);
    tolerate_unprivileged(send_report(interface_ip), &TOLD)
        .with_context(|| format!("the IGMP report for {PTP_GROUP} on {interface_ip}"))
}

fn tolerate_unprivileged(sent: std::io::Result<()>, told: &AtomicBool) -> std::io::Result<()> {
    match sent {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            if !told.swap(true, Ordering::Relaxed) {
                log::info!("[NET] no right to send the PTP group's IGMP report ({e}): a second program in the group on this interface can hold back the membership refresh, unless one of them runs as root / administrator (the dsync service does)");
            }
            Ok(())
        }
        other => other,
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

    /// The real socket calls: on Windows the CI runner is an administrator, so the send itself
    /// must work; an unprivileged Linux run stops at the raw socket, which is tolerated.
    #[test]
    fn the_report_goes_out_through_a_real_socket_235() {
        #[cfg(windows)]
        {
            let (_, ip) = crate::net::get_default_interface().expect("an interface");
            send_report(ip).expect("an administrator sends the report");
        }
        #[cfg(not(windows))]
        report_membership(Ipv4Addr::LOCALHOST).expect("sent, or no right to a raw socket");
    }

    #[test]
    fn no_right_to_a_raw_socket_is_no_failure_and_told_once_235() {
        let told = AtomicBool::new(false);
        let denied = || Err(std::io::Error::from(ErrorKind::PermissionDenied));
        assert!(tolerate_unprivileged(denied(), &told).is_ok());
        assert!(told.load(Ordering::Relaxed));
        assert!(tolerate_unprivileged(denied(), &told).is_ok());
        let down = Err(std::io::Error::from(ErrorKind::NetworkUnreachable));
        assert!(tolerate_unprivileged(down, &told).is_err());
        assert!(tolerate_unprivileged(Ok(()), &told).is_ok());
    }
}
