//! Npcap-based PTP network implementation for Windows.
//!
//! Uses Npcap for packet capture with HIGH PRECISION timestamps that are
//! synchronized with system time. This uses KeQuerySystemTimePrecise() which
//! provides microsecond-level precision AND tracks system clock adjustments.
//!
//! Key: we request PCAP_TSTAMP_HOST_HIPREC, which uses KeQuerySystemTimePrecise() internally -
//! NOT the default UNSYNCED mode.
//!
//! dsync#136: Npcap is loaded at run time ([`crate::wpcap`]); a PC without it gets a typed
//! [`crate::wpcap::NpcapMissing`] error from every entry point here, never a failed process start.

use crate::wpcap::{Capture, CaptureSettings, Device};
use anyhow::{anyhow, Result};
use log::{debug, info, warn};
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PTP_EVENT_PORT: u16 = 319;
const PTP_GENERAL_PORT: u16 = 320;
const PTP_MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);

/// Create ONE socket that joins the PTP multicast group `224.0.1.129` on
/// `iface_ip`, purely to hold the IGMP membership for the process lifetime
/// (membership is released when the socket is closed).
///
/// dsync#109: this socket binds an EPHEMERAL port (`net::igmp_join_bind_addr`),
/// NOT the PTP ports 319/320. IGMP membership is per interface+group, not per
/// port, and pcap's own BPF filter (not this socket) selects the captured PTP
/// traffic — so binding 319/320 was a pointless exclusive claim that collided
/// with the virtual soundcard's `ptp.exe` on the same host (dsync, a
/// boot-time service, bound first; `ptp.exe`, started later without
/// `SO_REUSEADDR`, lost both ports with WSAEADDRINUSE). One socket for the
/// group is sufficient; the old per-port pair (319 AND 320) and the now-pointless
/// `SO_REUSEADDR` (it existed only to re-bind the fixed PTP ports) are both gone.
fn join_multicast(iface_ip: Ipv4Addr) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;

    let addr = crate::net::igmp_join_bind_addr();
    socket.bind(&addr.into())?;

    socket.join_multicast_v4(&PTP_MULTICAST, &iface_ip)?;
    socket.set_multicast_loop_v4(false)?;
    socket.set_nonblocking(true)?;

    Ok(socket.into())
}

/// Whether the Npcap runtime loads on this PC (dsync#136: the loader is the probe).
#[doc(hidden)] // a service internal (its pcap NTP transport), not the library API
pub fn wpcap_runtime_available() -> bool {
    crate::wpcap::available().is_ok()
}

/// Every Npcap capture device. Without the Npcap runtime: a [`crate::wpcap::NpcapMissing`] error.
#[doc(hidden)] // dsync#136: a service internal (its pcap NTP transport), not the library API
pub fn list_devices() -> Result<Vec<Device>> {
    crate::wpcap::devices()
}

/// Find the Npcap device matching `interface_name` by name, description, or
/// an IP-address substring in its address list.
///
/// Shared by the PTP capture path (below) — the NTP kernel-timestamped
/// transport (dsync#53) uses `find_device_for_ntp_server` instead
/// (selection by NTP-server reachability, not by inherited PTP interface
/// name — see that function's doc comment for why).
#[doc(hidden)] // dsync#136: a service internal (its pcap NTP transport), not the library API
pub fn find_device(interface_name: &str) -> Result<Device> {
    let devices = list_devices()?;
    devices
        .iter()
        .find(|d| {
            d.name.contains(interface_name)
                || d.desc
                    .as_ref()
                    .map(|desc| desc.contains(interface_name))
                    .unwrap_or(false)
        })
        .or_else(|| {
            // Try matching by IP address in description
            devices.iter().find(|d| {
                d.addresses
                    .iter()
                    .any(|addr| format!("{:?}", addr.addr).contains(interface_name))
            })
        })
        .cloned()
        .ok_or_else(|| {
            let available: Vec<String> = devices
                .iter()
                .map(|d| format!("{} ({:?})", d.name, d.desc))
                .collect();
            anyhow!(
                "Interface '{}' not found. Available: {:?}",
                interface_name,
                available
            )
        })
}

/// Select which Npcap device to capture PTP on (camera-box issue 1073).
///
/// On a MULTI-HOMED box a restricting `gm_allowlist` names the trusted
/// grandmaster network; this picks the device whose OWN subnet is on that
/// network, via the pure, unit-tested `GmAllowlist::select_interface`. Because
/// `NpcapPtpNetwork::new` drives BOTH the IGMP membership join AND the pcap
/// capture off the chosen device, both then attach to the NIC that actually
/// reaches the rig grandmaster — not whichever NIC `net::get_default_interface`
/// happened to enumerate first.
///
/// Falls back to the historical name-based `find_device(fallback_name)` when the
/// allowlist gives no discriminating signal (unrestricted, or no device on a
/// trusted subnet), so single-homed and no-allowlist boxes are byte-identical to
/// before. This mirrors the dual-homed selection already proven for the NTP
/// transport (`find_device_for_ntp_server`, dsync#53).
///
/// Returns `(device, Some(matched_ip))` when the allowlist uniquely selects a
/// trusted-subnet interface — `matched_ip` is the EXACT address that matched, so
/// the caller joins the multicast group on it (review 🔵: on a multi-IP NIC the
/// device's first IPv4 could differ from the trusted one). `(device, None)` for
/// the fallback path, where the caller joins on the device's first IPv4.
#[doc(hidden)] // dsync#136: a service internal (its pcap NTP transport), not the library API
pub fn find_ptp_capture_device(
    gm_allowlist: &crate::gm_filter::GmAllowlist,
    fallback_name: &str,
) -> Result<(Device, Option<Ipv4Addr>)> {
    let devices = list_devices()?;

    // One (ip, netmask) candidate per device IPv4 address, remembering which
    // device each came from (a device can carry several addresses).
    let mut candidates: Vec<(Ipv4Addr, Option<Ipv4Addr>)> = Vec::new();
    let mut candidate_device_idx: Vec<usize> = Vec::new();
    for (idx, d) in devices.iter().enumerate() {
        for a in &d.addresses {
            if let std::net::IpAddr::V4(ip) = a.addr {
                if !ip.is_loopback() {
                    let netmask = match a.netmask {
                        Some(std::net::IpAddr::V4(nm)) => Some(nm),
                        _ => None,
                    };
                    candidates.push((ip, netmask));
                    candidate_device_idx.push(idx);
                }
            }
        }
    }

    let matches = gm_allowlist.best_interface_matches(&candidates);
    // Distinct DEVICES among the best-scoring candidates. A single device with
    // several matching addresses is NOT ambiguity; two different NICs are.
    let mut matched_devices: Vec<usize> =
        matches.iter().map(|&ci| candidate_device_idx[ci]).collect();
    matched_devices.sort_unstable();
    matched_devices.dedup();

    match matched_devices.len() {
        1 => {
            let ci = matches[0];
            let device = devices[candidate_device_idx[ci]].clone();
            let matched_ip = candidates[ci].0;
            info!(
                "camera-box issue 1073: selected PTP capture interface {} ({}) — on the trusted \
                 grandmaster subnet per gm_allowlist (dual-homed-safe)",
                device.name, matched_ip
            );
            return Ok((device, Some(matched_ip)));
        }
        n if n >= 2 => {
            // Review 🟡: an over-broad allowlist (e.g. a /16 spanning both the rig
            // and mbc subnets) matches several distinct NICs equally. Rather than
            // let pcap enumeration order silently decide — and possibly flip a
            // previously-working box to the wrong NIC — keep the OS default
            // interface (the pre-change behavior, never WORSE than before) and
            // warn loudly to narrow the allowlist.
            warn!(
                "camera-box issue 1073: gm_allowlist matches {} distinct interfaces — too broad to \
                 disambiguate the PTP capture interface; keeping the default interface. Narrow the \
                 allowlist to the grandmaster's subnet (e.g. a /24) or its exact IP (/32).",
                n
            );
        }
        _ => {} // 0 — no interface on a trusted subnet; fall through to default.
    }

    let device = find_device(fallback_name)?;
    info!(
        "PTP capture interface by default enumeration: {} ({:?}) — gm_allowlist gave no unambiguous \
         subnet preference (unrestricted, no interface on a trusted subnet, or too broad)",
        device.name, device.desc
    );
    Ok((device, None))
}

/// The device's first non-loopback IPv4 address.
///
/// Shared by the PTP capture path (below) and the NTP kernel-timestamped
/// transport (dsync#53).
#[doc(hidden)] // dsync#136: a service internal (its pcap NTP transport), not the library API
pub fn device_ipv4(device: &Device) -> Result<Ipv4Addr> {
    device
        .addresses
        .iter()
        .find_map(|a| {
            if let std::net::IpAddr::V4(ip) = a.addr {
                if !ip.is_loopback() {
                    return Some(ip);
                }
            }
            None
        })
        .ok_or_else(|| anyhow!("No IPv4 address found on device"))
}

/// Open an Npcap capture with `HostHighPrec` (`KeQuerySystemTimePrecise()`)
/// timestamps and the given BPF filter applied.
///
/// Shared by the PTP capture path (below) and the NTP kernel-timestamped
/// transport (dsync#53) — both need the same precise-timestamp capture
/// setup, differing only in which traffic the filter selects.
#[doc(hidden)] // dsync#136: a service internal (its pcap NTP transport), not the library API
pub fn open_hiprec_capture(device: &Device, bpf_filter: &str) -> Result<Capture> {
    info!("[TS] Requesting HostHighPrec timestamps (KeQuerySystemTimePrecise)");

    let mut capture = Capture::open(
        device,
        CaptureSettings {
            promisc: false, // Don't use promiscuous - rely on the traffic actually reaching this NIC
            immediate: true, // Critical: disable buffering for lowest latency
            snaplen: 256,   // PTP/NTP packets are both small
            timeout_ms: 1,  // 1ms timeout for responsiveness
            host_hiprec: true,
        },
    )?;

    capture.filter(bpf_filter)?;
    info!("[Filter] Applied BPF: {}", bpf_filter);
    info!("[TS] Using HostHighPrec timestamps (KeQuerySystemTimePrecise)");

    Ok(capture)
}

/// Convert a pcap capture timestamp (seconds, microseconds) to `SystemTime`.
///
/// Shared by the PTP capture path (below) and the NTP kernel-timestamped
/// transport (dsync#53).
#[doc(hidden)] // dsync#136: a service internal (its pcap NTP transport), not the library API
pub fn pcap_ts_to_systemtime(ts_sec: i64, ts_usec: i64) -> SystemTime {
    let duration = Duration::new(ts_sec as u64, (ts_usec * 1000) as u32);
    UNIX_EPOCH + duration
}

/// One open PTP capture: the pcap handle, the socket that holds the IGMP membership, and where
/// they were opened.
struct PtpCapture {
    capture: Capture,
    // Keep the socket alive for IGMP multicast membership (dropped on close);
    // ONE ephemeral-port socket holds the 224.0.1.129 membership (dsync#109).
    igmp_sock: UdpSocket,
    /// The Npcap device name (a replaced NIC is another device) and the IPv4 joined on.
    device_name: String,
    iface_ip: Ipv4Addr,
}

/// Select the PTP capture device and the IPv4 to join on: the trusted grandmaster subnet of
/// `gm_allowlist` (camera-box issue 1073), then (a re-join, dsync#112) the device that carries
/// `home`, then the name fallback -- the pure order is `net::choose_capture_device`. The startup
/// passes `home = None`.
fn select_ptp_device(
    interface_name: &str,
    gm_allowlist: &crate::gm_filter::GmAllowlist,
    home: Option<Ipv4Addr>,
) -> Result<(Device, Ipv4Addr)> {
    // camera-box issue 1073: on a multi-homed box prefer the interface on the
    // trusted grandmaster subnet (gm_allowlist); otherwise the historical
    // name-based selection. Both the IGMP join and the capture use the
    // chosen device, so they land on the NIC that reaches the rig GM.
    let by_rule = find_ptp_capture_device(gm_allowlist, interface_name);
    // Only a re-join without a trusted-subnet match looks for the home device.
    let home_device = crate::net::home_to_look_up(&by_rule, home)
        .and_then(|ip| device_with_ip(ip).map(|device| (device, ip)));
    let (device, chosen_ip) = crate::net::choose_capture_device(by_rule, home_device)?;
    info!("Found device: {} ({:?})", device.name, device.desc);

    // Extract interface IP for the multicast join. Prefer the allowlist-MATCHED
    // address (review 🔵: on a multi-IP NIC device_ipv4's first address could
    // differ from the trusted one we selected on) or the home address; fall back
    // to the device's first IPv4 on the name-based path.
    let iface_ip = match chosen_ip {
        Some(ip) => ip,
        None => device_ipv4(&device)?,
    };
    info!("Using interface IP {} for multicast join", iface_ip);
    Ok((device, iface_ip))
}

/// dsync#131 / #212 — the capture device of the PINNED interface `spec` (one name or a list),
/// its IPv4 and the listed name chosen: a listed adapter (friendly name or GUID) must be usable
/// now (`net::pinned_choice` in `order`, `net::rejoin_order` from the listed name joined), and
/// the device is the one carrying that address. Otherwise a
/// [`crate::net::PinnedInterfaceUnavailable`] (the controller names the NIC / the list in the
/// alarm) — never another device, never the subnet rule.
fn select_pinned_device(
    spec: &str,
    order: crate::net::PinnedOrder<'_>,
) -> Result<(Device, Ipv4Addr, String)> {
    let (name, ip) = crate::net::pinned_choice(spec, order).usable()?;
    let (device, ip) = select_pinned_device_at(&name, ip)?;
    Ok((device, ip, name))
}

/// dsync#131 — the Npcap device of the pinned interface `name` at the IPv4 the caller already
/// approved (the startup's `pinned_wait`, which applies the link-local grace).
fn select_pinned_device_at(name: &str, ip: Ipv4Addr) -> Result<(Device, Ipv4Addr)> {
    let device = device_with_ip(ip).ok_or_else(|| {
        anyhow!("pinned PTP interface {name} ({ip}): no Npcap device carries {ip}")
    })?;
    info!(
        "Pinned PTP interface {} ({}): Npcap device {} ({:?})",
        name, ip, device.name, device.desc
    );
    Ok((device, ip))
}

/// dsync#112 — the capture device that carries exactly `ip` now, if any.
fn device_with_ip(ip: Ipv4Addr) -> Option<Device> {
    list_devices().ok()?.into_iter().find(|d| {
        d.addresses
            .iter()
            .any(|a| a.addr == std::net::IpAddr::V4(ip))
    })
}

/// Open the PTP capture and the IGMP membership on the selected device. The startup and the
/// re-join (dsync#112) both open through here.
fn open_ptp_capture(device: Device, iface_ip: Ipv4Addr) -> Result<PtpCapture> {
    // CRITICAL: Join the multicast group via ONE ephemeral-port socket to
    // trigger IGMP membership (dsync#109: NOT bound to 319/320, so a
    // a DVS ptp.exe on the same host keeps both PTP ports).
    let igmp_sock = join_multicast(iface_ip)?;
    info!(
        "Joined PTP multicast group 224.0.1.129 on {} via an ephemeral-port IGMP socket \
         (ports 319/320 left free for a DVS ptp.exe on the same host — dsync#109)",
        iface_ip
    );

    // Apply BPF filter to only capture PTP multicast. The IGMP-join socket
    // above binds an ephemeral port, not 319/320, so DVS keeps exclusive
    // ownership of both PTP ports (dsync#109); this filter only scopes
    // which packets pcap decodes and never claims a port.
    // dsync#200: and in its 802.1Q-tagged form (a VLAN virtual adapter, dsg's `Dante70`).
    let ptp_filter = crate::frame::vlan_aware_filter(
        "udp and dst host 224.0.1.129 and (dst port 319 or dst port 320)",
    );
    let capture = open_hiprec_capture(&device, &ptp_filter)?;

    Ok(PtpCapture {
        capture,
        igmp_sock: igmp_sock,
        device_name: device.name,
        iface_ip,
    })
}

/// PTP network using Npcap with HostHighPrec timestamps
pub struct NpcapPtpNetwork {
    /// dsync#112: `None` after a re-join could not open a capture; nothing is received until
    /// the next attempt.
    open: Option<PtpCapture>,
    using_hiprec: bool,
    /// The default-interface hint the device is selected with (the name-based fallback).
    hint: String,
    /// The trusted-source allowlist the device is selected by (camera-box issue 1073).
    gm_allowlist: crate::gm_filter::GmAllowlist,
    /// `(device, IPv4)` of the last capture that opened: what a re-join's `changed` compares with.
    last_join: (String, Ipv4Addr),
    /// The address the grandmaster's time was last received on (a time message,
    /// `ptp::is_time_message`): the device that carries it comes before the name fallback in a
    /// re-join. `None` until one arrives: the startup address is no home (dsync#230, alex-nb: a
    /// startup on the Wi-Fi, before the Dante NIC had its lease, held every re-join there).
    home_ip: Option<Ipv4Addr>,
    /// dsync#131: the pinned interface (#212: one name or a canonical list); when set, the
    /// startup and every re-join use only a listed device (`select_pinned_device`).
    pinned: Option<String>,
    /// dsync#212: the listed name the capture is joined on now (`RejoinOutcome::pinned_name`);
    /// a re-join of a list stays on it while the trusted GM flows, else moves on after it
    /// (`net::rejoin_order`). `None` when not pinned.
    pinned_joined: Option<String>,
    /// dsync#161: a failing read (the adapter vanished) is reported and retried at a bounded
    /// rate, not on every 1 ms poll.
    recv_gate: crate::recv_errors::RecvErrorGate,
}

impl NpcapPtpNetwork {
    /// `pinned` (dsync#131): the pinned interface (#212: the canonical list) and the IPv4 the
    /// startup approved for it; it alone selects the device, now and at every re-join. When
    /// pinned, `interface_name` is the LISTED name the startup chose (`net::pinned_choice`).
    pub fn new(
        interface_name: &str,
        gm_allowlist: &crate::gm_filter::GmAllowlist,
        pinned: Option<(String, Ipv4Addr)>,
    ) -> Result<Self> {
        info!(
            "Initializing Npcap capture (default-interface hint: {}, pinned: {:?})",
            interface_name, pinned
        );
        let (device, ip) = match &pinned {
            Some((_, ip)) => select_pinned_device_at(interface_name, *ip)?,
            None => select_ptp_device(interface_name, gm_allowlist, None)?,
        };
        let open = open_ptp_capture(device, ip)?;

        // Assume HostHighPrec is available on modern Npcap (1.20+)
        let using_hiprec = true;

        if using_hiprec {
            info!("Npcap capture initialized with HIGH PRECISION synchronized timestamps");
        } else {
            warn!("Npcap capture using default timestamps (may drift from system time)");
        }

        let last_join = (open.device_name.clone(), open.iface_ip);
        Ok(NpcapPtpNetwork {
            open: Some(open),
            using_hiprec,
            hint: interface_name.to_string(),
            gm_allowlist: gm_allowlist.clone(),
            last_join,
            home_ip: None,
            pinned_joined: pinned.as_ref().map(|_| interface_name.to_string()),
            pinned: pinned.map(|(name, _)| name),
            recv_gate: crate::recv_errors::RecvErrorGate::new(),
        })
    }

    /// dsync#206: the startup's open failed (at boot the Npcap device list can lag the adapter
    /// list): NO capture yet, the state a failed re-join leaves. The controller's re-join (#112)
    /// selects and opens on its schedule through the same `select_ptp_device` /
    /// `open_ptp_capture`; `ip` (the default interface's) is only the last join (no home until the
    /// grandmaster is heard, dsync#230). Unpinned only: a pinned startup waits in `pinned_wait`. Hostname
    /// allowlist entries are not resolved here: every re-join resolves them before it selects.
    pub fn unopened(
        interface_name: &str,
        ip: Ipv4Addr,
        gm_allowlist: &crate::gm_filter::GmAllowlist,
    ) -> Self {
        NpcapPtpNetwork {
            open: None,
            using_hiprec: true,
            hint: interface_name.to_string(),
            gm_allowlist: gm_allowlist.clone(),
            // No capture ever opened: the first re-join's `changed` is not claimed against a
            // friendly name that is never a device name (`\Device\NPF_{GUID}`).
            last_join: (String::new(), ip),
            home_ip: None,
            pinned: None,
            pinned_joined: None,
            recv_gate: crate::recv_errors::RecvErrorGate::new(),
        }
    }

    /// The device and the IPv4 of the last capture that opened (`/status.ptp_interface`).
    pub fn joined(&self) -> (&str, Ipv4Addr) {
        (self.last_join.0.as_str(), self.last_join.1)
    }
}

impl crate::network::PtpNetwork for NpcapPtpNetwork {
    fn recv_packet(&mut self) -> Result<Option<(Vec<u8>, usize, SystemTime, Option<Ipv4Addr>)>> {
        let using_hiprec = self.using_hiprec;
        let Some(open) = self.open.as_mut() else {
            return Ok(None);
        };
        let joined_ip = open.iface_ip;
        // dsync#161: a failing capture is read again only after its back-off.
        let now = Instant::now();
        if !self.recv_gate.ready(now) {
            return Ok(None);
        }
        let received = open.capture.next_packet();
        if received.is_ok() {
            if let Some(event) = self.recv_gate.on_ok(now) {
                event.log("[Npcap]");
            }
        }
        match received {
            Ok(Some(packet)) => {
                let data = packet.data;

                // Use Npcap's HostHighPrec timestamps - these are both precise AND synced
                // with system time (using KeQuerySystemTimePrecise on Windows 8+)
                let stamp = packet.ts;
                let ts = if using_hiprec {
                    // Npcap provides high-precision timestamps synced with system time
                    let ts = pcap_ts_to_systemtime(stamp.tv_sec as i64, stamp.tv_usec as i64);
                    debug!(
                        "[TS] Npcap HostHighPrec: {}.{:06}",
                        stamp.tv_sec, stamp.tv_usec
                    );
                    ts
                } else {
                    // Fallback to SystemTime::now() if HostHighPrec not available
                    SystemTime::now()
                };

                // Extract source IP / dest port / UDP payload from the
                // Ethernet+IPv4+UDP frame (dsync#53: shared pure parser,
                // also used by the NTP kernel-timestamped transport).
                let Some((source_ip, dst_port, payload)) = crate::frame::parse_udp_frame(data)
                else {
                    return Ok(None);
                };

                // Check destination port for PTP (319 or 320)
                if dst_port != PTP_EVENT_PORT && dst_port != PTP_GENERAL_PORT {
                    return Ok(None);
                }

                let payload_len = payload.len();

                if payload_len > 0 {
                    let mut result = vec![0u8; payload_len];
                    result.copy_from_slice(payload);

                    debug!(
                        "[Npcap] PTP payload {} bytes from {}",
                        payload_len, source_ip
                    );
                    // dsync#112: the grandmaster's time arrives on this capture, so its
                    // address is the home a re-join looks for (nothing else moves it).
                    if crate::ptp::is_time_message(&result) {
                        self.home_ip = Some(joined_ip);
                    }
                    Ok(Some((result, payload_len, ts, Some(source_ip))))
                } else {
                    Ok(None)
                }
            }
            Ok(None) => {
                // Normal timeout - no packet available
                Ok(None)
            }
            Err(e) => {
                // dsync#161: the gate is the one report of a failing capture (a transition
                // WARN, a count every 10 s, the recovery); the callers see nothing to read, so
                // neither the follower nor the service loop repeats it per poll. Liveness is
                // judged by time messages and the re-join runs on staleness (dsync#112).
                let text = format!("{e:#}");
                if let Some(event) = self.recv_gate.on_error(now, &text) {
                    event.log("[Npcap]");
                }
                debug!(
                    "[Npcap] recv error {} of this stretch: {}; next read in {:?}",
                    self.recv_gate.errors(),
                    text,
                    self.recv_gate.backoff(now)
                );
                Ok(None)
            }
        }
    }

    fn reset(&mut self) -> Result<()> {
        // Npcap doesn't need explicit reset
        Ok(())
    }

    fn refresh_membership(&mut self) -> Result<()> {
        let Some(open) = self.open.as_ref() else {
            return Ok(());
        };
        // dsync#235: the one socket holding the membership leaves and joins again, and the
        // report is also sent by ourselves (a second program in the group holds the kernel's).
        crate::net::refresh_group(&[&open.igmp_sock], open.iface_ip)?;
        crate::net::report_membership(open.iface_ip)
    }

    /// dsync#112 — re-open the capture after a NIC swap (a dead handle keeps failing with
    /// ERROR_DEVICE_REMOVED) or any other silence: the startup selection with the home address
    /// (the trusted subnet, then the device that carries the home address, then the name
    /// fallback), on the default interface and the allowlist resolved NOW.
    fn rejoin(
        &mut self,
        trusted: crate::network::TrustedPtp,
    ) -> Result<crate::network::RejoinOutcome> {
        // dsync#131: a pinned interface alone selects the device; not usable now = a typed
        // error before the old capture is dropped. dsync#215: a list stays on the joined NIC
        // only while the caller's TRUSTED grandmaster flows there (`net::rejoin_order`).
        if let Some(spec) = self.pinned.clone() {
            let joined = self.pinned_joined.clone().unwrap_or_default();
            let order = crate::net::rejoin_order(&joined, trusted);
            let (device, ip, name) = select_pinned_device(&spec, order)?;
            return self.reopen(device, ip, Some(name));
        }
        // A replaced NIC is another adapter under another name, so the name-based fallback
        // re-reads the default interface; the old hint stays when none resolves.
        match crate::net::get_default_interface() {
            Ok((name, _)) => self.hint = name,
            Err(e) => warn!(
                "[NET] no default interface ({}); re-joining with the hint {}",
                e, self.hint
            ),
        }
        // Hostname allowlist entries are resolved again, like at startup, so the capture NIC is
        // chosen on the grandmaster's CURRENT subnet.
        if self.gm_allowlist.has_hostnames() {
            let outcome = self.gm_allowlist.resolve(&crate::gm_filter::StdResolver);
            info!(
                "gm_allowlist: re-join hostname resolution {:?} (unresolved: {:?})",
                outcome.new_resolved,
                self.gm_allowlist.unresolved_hostnames()
            );
        }
        // Select BEFORE dropping anything: a selection failure keeps the old capture.
        let (device, ip) = select_ptp_device(&self.hint, &self.gm_allowlist, self.home_ip)?;
        self.reopen(device, ip, None)
    }

    /// dsync#239 — the capture and the IGMP join on the device that carries `ip` (the NIC on
    /// the grandmaster's subnet). Looked up BEFORE anything is dropped: no device = the old
    /// capture stays. Never on a pinned node (#131).
    fn rejoin_at(&mut self, ip: Ipv4Addr) -> Result<crate::network::RejoinOutcome> {
        if self.pinned.is_some() {
            return Err(anyhow!(
                "a pinned PTP capture does not follow the grandmaster's subnet"
            ));
        }
        let device =
            device_with_ip(ip).ok_or_else(|| anyhow!("no Npcap device carries {ip} now"))?;
        info!(
            "PTP capture moves to the grandmaster's subnet: {} ({:?}) at {}",
            device.name, device.desc, ip
        );
        self.reopen(device, ip, None)
    }
}

impl NpcapPtpNetwork {
    /// Drop the old (possibly dead) handle and its IGMP membership, and open on the selected
    /// device. When the new capture cannot open, there is none until the next attempt.
    /// `pinned_name` (dsync#212): the listed name of a pinned re-join, `None` unpinned.
    fn reopen(
        &mut self,
        device: Device,
        ip: Ipv4Addr,
        pinned_name: Option<String>,
    ) -> Result<crate::network::RejoinOutcome> {
        self.open = None;
        let open = open_ptp_capture(device, ip)?;
        let (iface, ip) = (open.device_name.clone(), open.iface_ip);
        info!("Npcap PTP capture re-opened on {} ({}) (rejoin)", iface, ip);
        // dsync#235: the join sends no report while a second program holds the group.
        if let Err(e) = crate::net::report_membership(ip) {
            warn!("[NET] {e:#}");
        }
        // dsync#206: the first open of an unopened start is not a change of interface.
        let changed =
            !self.last_join.0.is_empty() && (self.last_join.0 != iface || self.last_join.1 != ip);
        self.last_join = (iface.clone(), ip);
        self.open = Some(open);
        // dsync#161: a new handle is read at once.
        self.recv_gate = crate::recv_errors::RecvErrorGate::new();
        self.pinned_joined = pinned_name.clone();
        Ok(crate::network::RejoinOutcome {
            iface,
            ip,
            changed,
            pinned_name,
        })
    }
}

/// Every Npcap device as `name: description` (a diagnostic listing).
pub fn list_npcap_devices() -> Result<Vec<String>> {
    let devices = list_devices()?;
    Ok(devices
        .iter()
        .map(|d| format!("{}: {:?}", d.name, d.desc))
        .collect())
}

#[cfg(test)]
mod tests;
