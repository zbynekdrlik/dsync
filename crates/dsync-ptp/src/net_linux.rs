//! The Linux PTP receive path: two UDP sockets on the PTP ports (319 event, 320 general), joined
//! to the PTP multicast group `224.0.1.129` on the default interface, with kernel receive
//! timestamps (`SO_TIMESTAMPNS`, see `crate::net::create_multicast_socket`).
//!
//! It was `RealPtpNetwork` in `main.rs`. It lives here beside the other platform backends
//! (`net_pcap`, `net_winsock`) so it can be unit-tested through its [`PtpSocketFactory`] seam:
//! the interface resolver and the socket opener are its two OS boundaries.
//!
//! dsync#112: [`PtpNetwork::rejoin`] joins again, first on the interface that now carries the
//! home address (where the grandmaster's time was last received), else on the startup resolver's
//! choice. A USB NIC that is re-plugged comes back as a new netdev (a new, higher ifindex, often a
//! new name); the kernel dropped the old socket's multicast membership with the old netdev, and
//! before this nothing ever joined again (only a service restart recovered).

use crate::net::{self, PinnedLookup};
use crate::network::{PtpNetwork, RejoinOutcome, TrustedPtp};
use crate::ptp::{PTP_EVENT_PORT, PTP_GENERAL_PORT};
use anyhow::Result;
use log::info;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::SystemTime;

/// The two OS boundaries of the Linux PTP receive path.
pub trait PtpSocketFactory {
    /// The interface to join the PTP group on, as `(name, IPv4)`, resolved now.
    fn resolve_interface(&mut self) -> Result<(String, Ipv4Addr)>;
    /// The name of the interface that carries exactly `ip` now, if any.
    fn interface_carrying(&mut self, ip: Ipv4Addr) -> Option<String>;
    /// One non-blocking PTP socket bound to `port` and joined to the PTP multicast group on `ip`.
    fn open(&mut self, port: u16, ip: Ipv4Addr) -> Result<UdpSocket>;
    /// dsync#131: what the pinned interface `name` is now (ONE name: a #212 list is walked by
    /// the backend through `net::choose_pinned`).
    fn lookup_pinned(&mut self, name: &str) -> PinnedLookup;
    /// dsync#235: send the PTP group's IGMP report on the interface that carries `ip`
    /// (`net::report_membership`).
    fn report(&mut self, ip: Ipv4Addr) {
        net::report_membership(ip);
    }
}

/// The production factory: the default-interface resolver and the kernel-timestamped multicast
/// socket of `crate::net`.
pub struct KernelSockets;

impl PtpSocketFactory for KernelSockets {
    fn resolve_interface(&mut self) -> Result<(String, Ipv4Addr)> {
        net::get_default_interface()
    }

    fn interface_carrying(&mut self, ip: Ipv4Addr) -> Option<String> {
        net::interface_with_ip(ip)
    }

    fn open(&mut self, port: u16, ip: Ipv4Addr) -> Result<UdpSocket> {
        net::create_multicast_socket(port, ip)
    }

    fn lookup_pinned(&mut self, name: &str) -> PinnedLookup {
        net::pinned_interface(name)
    }
}

/// The event (319) and general (320) sockets of one join, and the interface they joined on.
struct Joined {
    event: UdpSocket,
    general: UdpSocket,
    /// dsync#258: a general message read while a Sync was still waiting ([`next_message`]).
    held: Option<Received>,
    iface: String,
    ip: Ipv4Addr,
}

/// Open the event and the general socket on `ip`. Either failing drops both. Every open (the
/// startup's, a re-join's) also sends the group's report: the kernel sends none while a second
/// program holds the group (dsync#235).
fn open_pair<F: PtpSocketFactory>(factory: &mut F, iface: String, ip: Ipv4Addr) -> Result<Joined> {
    let event = factory.open(PTP_EVENT_PORT, ip)?;
    let general = factory.open(PTP_GENERAL_PORT, ip)?;
    factory.report(ip);
    Ok(Joined {
        event,
        general,
        held: None,
        iface,
        ip,
    })
}

/// One received message: the bytes, their count, the kernel's receive stamp, the sender.
type Received = (Vec<u8>, usize, SystemTime, Option<Ipv4Addr>);

/// The next message of the two sockets, a Sync always before its Follow_Up (dsync#258).
///
/// The event socket goes first, but both messages may arrive between its read and the general
/// socket's. So a general message is handed out only once the event socket was seen empty AFTER
/// that message was read; until then it waits in `held`.
fn next_message<T>(
    held: &mut Option<T>,
    mut event: impl FnMut() -> Result<Option<T>>,
    general: impl FnOnce() -> Result<Option<T>>,
) -> Result<Option<T>> {
    if let Some(got) = event()? {
        return Ok(Some(got));
    }
    if let Some(got) = held.take() {
        return Ok(Some(got));
    }
    let Some(got) = general()? else {
        return Ok(None);
    };
    *held = Some(got);
    if let Some(sync) = event()? {
        return Ok(Some(sync));
    }
    Ok(held.take())
}

/// Read one message from `sock`, `None` when nothing is queued.
fn read_one(sock: &UdpSocket) -> Result<Option<Received>> {
    let mut buf = [0u8; 2048];
    Ok(net::recv_with_timestamp(sock, &mut buf)?
        .map(|(size, ts, source_ip)| (buf[..size].to_vec(), size, ts, source_ip)))
}

/// Read and discard everything queued on `sock`.
fn drain(sock: &UdpSocket) {
    let mut buf = [0u8; 2048];
    loop {
        match sock.recv_from(&mut buf) {
            Ok(_) => continue,
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

/// Linux PTP network: kernel-timestamped UDP multicast sockets.
pub struct UdpPtpNetwork<F: PtpSocketFactory = KernelSockets> {
    factory: F,
    /// `None` after a re-join could not open the new pair: nothing is received until the next
    /// attempt.
    joined: Option<Joined>,
    /// `(name, IPv4)` of the last join that worked, kept through a failed re-join: what a re-join's
    /// `changed` compares with.
    last_join: (String, Ipv4Addr),
    /// The address the grandmaster's time was last received on (a time message,
    /// `ptp::is_time_message`): the interface that carries it is where a re-join goes first.
    /// `None` until one arrives: the startup address is no home (dsync#230, alex-nb: a startup
    /// on the Wi-Fi, before the Dante NIC had its lease, held every re-join there).
    home_ip: Option<Ipv4Addr>,
    /// dsync#131: the pinned interface (`system.interface` / `--interface`; #212: one name or
    /// a canonical list `a,b`). When set, a re-join joins only a listed NIC (no home address, no
    /// resolver) and waits for one otherwise.
    pinned: Option<String>,
}

impl<F: PtpSocketFactory> UdpPtpNetwork<F> {
    /// Join on an interface the caller already resolved (startup waits for one with its own
    /// retry loop).
    pub fn join(mut factory: F, iface: String, ip: Ipv4Addr) -> Result<Self> {
        let joined = open_pair(&mut factory, iface.clone(), ip)?;
        info!(
            "Joined Multicast Groups on {} ({}) - Kernel timestamping",
            joined.iface, joined.ip
        );
        Ok(UdpPtpNetwork {
            factory,
            joined: Some(joined),
            last_join: (iface, ip),
            home_ip: None,
            pinned: None,
        })
    }

    /// dsync#206: the startup's open failed: NO sockets yet (the state a failed re-join
    /// leaves), `iface` / `ip` the startup choice as the last join (no home until the grandmaster is heard,
    /// dsync#230). The controller's
    /// re-join (#112) opens it on its schedule through the same `open_pair`.
    pub fn unopened(factory: F, iface: String, ip: Ipv4Addr) -> Self {
        UdpPtpNetwork {
            factory,
            joined: None,
            last_join: (iface, ip),
            home_ip: None,
            pinned: None,
        }
    }

    /// dsync#131: pin every later re-join to the interface `name` (`None` = not pinned). The
    /// startup join is the caller's (it waits for the pinned NIC's IPv4 itself).
    pub fn pinned_to(mut self, name: Option<String>) -> Self {
        self.pinned = name;
        self
    }

    /// The interface the sockets are joined on.
    pub fn interface(&self) -> Option<(&str, Ipv4Addr)> {
        self.joined.as_ref().map(|j| (j.iface.as_str(), j.ip))
    }
}

impl<F: PtpSocketFactory> PtpNetwork for UdpPtpNetwork<F> {
    fn recv_packet(&mut self) -> Result<Option<Received>> {
        let Some(joined) = self.joined.as_mut() else {
            return Ok(None);
        };
        let received = next_message(
            &mut joined.held,
            || read_one(&joined.event),
            || read_one(&joined.general),
        )?;
        let joined_ip = joined.ip;
        let Some((data, size, ts, source_ip)) = received else {
            return Ok(None);
        };
        // dsync#112: the grandmaster's time arrives on this join, so its address is the home a
        // re-join looks for. Nothing else moves it: the sockets bind INADDR_ANY:319/320, and a
        // stray datagram on a fallback join must not make that join the home.
        if crate::ptp::is_time_message(&data) {
            self.home_ip = Some(joined_ip);
        }
        Ok(Some((data, size, ts, source_ip)))
    }

    fn reset(&mut self) -> Result<()> {
        // Drain buffers to prevent processing old packets after a clock step
        if let Some(joined) = self.joined.as_mut() {
            joined.held = None;
            drain(&joined.event);
            drain(&joined.general);
        }
        Ok(())
    }

    fn refresh_membership(&mut self) -> Result<()> {
        let Some(joined) = self.joined.as_ref() else {
            return Ok(());
        };
        // dsync#235: both sockets leave first, or the kernel's count stays above 0 and no
        // report goes out. A second program in the group keeps it above 0 anyway: the report
        // is also sent by ourselves.
        let ip = joined.ip;
        net::refresh_group(&[&joined.event, &joined.general], ip)?;
        self.factory.report(ip);
        Ok(())
    }

    fn rejoin(&mut self, trusted: TrustedPtp) -> Result<RejoinOutcome> {
        // The interface NOW. First the one that carries the home address (where PTP was last
        // received): a re-plugged NIC comes back with a new, higher ifindex and often a new name,
        // and the listing-ordered startup resolver may answer another interface first (tailscale,
        // docker, a bridge). Only when no interface carries it, the startup resolver (a DHCP move
        // to a new address); when that finds none either, the old pair stays.
        //
        // dsync#131: a PINNED interface is the only candidate. Not usable now (missing, no
        // IPv4) = a typed error BEFORE anything is closed: the controller names the NIC in the
        // clock alarm and looks again in seconds; another NIC is never joined.
        //
        // dsync#212: a pinned LIST takes a listed NIC that carries an IPv4 now: the joined one
        // again while the TRUSTED grandmaster still flows on it (#215: the caller's `trusted`),
        // else the next listed one (`net::rejoin_order`): the cable moved to the other port.
        let (iface, ip) = match &self.pinned {
            Some(spec) => {
                let factory = &mut self.factory;
                let order = net::rejoin_order(&self.last_join.0, trusted);
                net::choose_pinned(spec, order, |name| factory.lookup_pinned(name)).usable()?
            }
            None => match self
                .home_ip
                .and_then(|home| Some((self.factory.interface_carrying(home)?, home)))
            {
                Some(found) => found,
                None => self.factory.resolve_interface()?,
            },
        };
        self.join_on(iface, ip)
    }

    fn rejoin_at(&mut self, ip: Ipv4Addr) -> Result<RejoinOutcome> {
        // dsync#239: the interface that carries `ip` NOW, or an error before anything closes
        // (the caller stays on its join). Never on a pinned node: the pin decides (#131).
        if self.pinned.is_some() {
            return Err(anyhow::anyhow!(
                "a pinned PTP receive path does not follow the grandmaster's subnet"
            ));
        }
        let iface = self
            .factory
            .interface_carrying(ip)
            .ok_or_else(|| anyhow::anyhow!("no interface carries {ip} now"))?;
        self.join_on(iface, ip)
    }
}

impl<F: PtpSocketFactory> UdpPtpNetwork<F> {
    /// Close the joined pair, then open one on `iface` / `ip` (the #112 re-join's tail).
    fn join_on(&mut self, iface: String, ip: Ipv4Addr) -> Result<RejoinOutcome> {
        // Close both old sockets FIRST: their membership may belong to a netdev that is gone,
        // and two pairs are never open at once.
        self.joined = None;
        // When the new pair cannot open, there are no sockets until the next attempt.
        let joined = open_pair(&mut self.factory, iface.clone(), ip)?;
        info!(
            "Joined Multicast Groups on {} ({}) - Kernel timestamping (rejoin)",
            iface, ip
        );
        let changed = self.last_join.0 != iface || self.last_join.1 != ip;
        self.joined = Some(joined);
        self.last_join = (iface.clone(), ip);
        let pinned_name = self.pinned.is_some().then(|| iface.clone());
        Ok(RejoinOutcome {
            iface,
            ip,
            changed,
            pinned_name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::PinnedInterfaceUnavailable;
    use anyhow::anyhow;
    use std::collections::{HashMap, VecDeque};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    /// Loopback addresses handed out so far, over EVERY test of this binary (they run in
    /// parallel): each socket gets its own 127.0.x.y, so no test can take an address another
    /// one just released and fool its "is it free?" probe.
    static LOOPBACKS: AtomicU32 = AtomicU32::new(0);

    fn next_loopback() -> Ipv4Addr {
        let n = LOOPBACKS.fetch_add(1, Ordering::SeqCst);
        Ipv4Addr::new(127, 0, (1 + n / 250) as u8, (1 + n % 250) as u8)
    }

    /// The two OS boundaries, scripted. The resolver answers from a queue; `carrying` says which
    /// interface carries an address now. The opener binds a REAL non-blocking UDP socket on its
    /// own loopback address (319/320 need root, so an ephemeral port) and can be told to fail on
    /// one port.
    #[derive(Default)]
    struct ScriptedSockets {
        interfaces: VecDeque<Result<(String, Ipv4Addr)>>,
        /// How often the startup resolver was asked.
        resolves: u32,
        carrying: HashMap<Ipv4Addr, String>,
        fail_port: Option<u16>,
        /// `(port, ip, the socket's own address)` of every socket opened.
        opened: Vec<(u16, Ipv4Addr, SocketAddr)>,
        /// Addresses that must already be released whenever a socket is opened.
        released_before_open: Vec<SocketAddr>,
        /// For every socket opened: were all of `released_before_open` free at that moment?
        free_at_open: Vec<bool>,
        /// dsync#131: what each pinned interface name is now (absent = missing).
        pinned: HashMap<String, PinnedLookup>,
        /// dsync#235: the address of every IGMP report sent.
        reports: Vec<Ipv4Addr>,
    }

    impl PtpSocketFactory for ScriptedSockets {
        fn report(&mut self, ip: Ipv4Addr) {
            self.reports.push(ip);
        }

        fn resolve_interface(&mut self) -> Result<(String, Ipv4Addr)> {
            self.resolves += 1;
            self.interfaces
                .pop_front()
                .unwrap_or_else(|| Err(anyhow!("No suitable IPv4 interface found")))
        }

        fn interface_carrying(&mut self, ip: Ipv4Addr) -> Option<String> {
            self.carrying.get(&ip).cloned()
        }

        fn open(&mut self, port: u16, ip: Ipv4Addr) -> Result<UdpSocket> {
            let all_free = self.released_before_open.iter().all(|&a| is_free(a));
            self.free_at_open.push(all_free);
            if self.fail_port == Some(port) {
                return Err(anyhow!("cannot join the PTP group on {ip}: No such device"));
            }
            let sock = UdpSocket::bind((next_loopback(), 0))?;
            sock.set_nonblocking(true)?;
            self.opened.push((port, ip, sock.local_addr()?));
            Ok(sock)
        }

        fn lookup_pinned(&mut self, name: &str) -> PinnedLookup {
            self.pinned
                .get(name)
                .copied()
                .unwrap_or(PinnedLookup::Missing)
        }
    }

    const ETH0: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 202);
    const ETH1: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 203);

    fn joined(script: ScriptedSockets) -> UdpPtpNetwork<ScriptedSockets> {
        UdpPtpNetwork::join(script, "eth0".to_string(), ETH0).expect("the startup join")
    }

    /// The address can be bound again: no socket holds it any more.
    fn is_free(addr: SocketAddr) -> bool {
        UdpSocket::bind(addr).is_ok()
    }

    fn addrs(net: &UdpPtpNetwork<ScriptedSockets>) -> Vec<SocketAddr> {
        net.factory.opened.iter().map(|o| o.2).collect()
    }

    /// Send one datagram to `to` and read it back through the network (whichever socket).
    fn round_trip(
        net: &mut UdpPtpNetwork<ScriptedSockets>,
        to: SocketAddr,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("sender");
        tx.send_to(payload, to).expect("send");
        for _ in 0..500 {
            if let Some((data, len, _, src)) = net.recv_packet().expect("recv") {
                assert_eq!(len, payload.len());
                assert_eq!(src, Some(Ipv4Addr::LOCALHOST));
                return Some(data);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }

    #[test]
    fn the_startup_join_opens_the_event_then_the_general_socket_and_both_receive_112() {
        let mut net = joined(ScriptedSockets::default());
        let ports: Vec<(u16, Ipv4Addr)> = net.factory.opened.iter().map(|o| (o.0, o.1)).collect();
        assert_eq!(ports, vec![(319, ETH0), (320, ETH0)]);
        assert_eq!(net.interface(), Some(("eth0", ETH0)));
        let a = addrs(&net);
        assert_eq!(
            round_trip(&mut net, a[0], b"sync").as_deref(),
            Some(&b"sync"[..])
        );
        assert_eq!(
            round_trip(&mut net, a[1], b"fup").as_deref(),
            Some(&b"fup"[..])
        );
        assert_eq!(
            net.recv_packet().expect("recv"),
            None,
            "nothing else queued"
        );
    }

    /// dsync#235: a second program in the group keeps the kernel's count above 0, so our own
    /// leave and join send no report. The startup join, the refresh and the re-join each send
    /// one themselves.
    #[test]
    fn every_join_and_refresh_sends_the_groups_report_itself_235() {
        let mut net = joined(ScriptedSockets::default());
        let started_on = net.last_join.1;
        assert_eq!(net.factory.reports, [started_on]);

        net.joined.as_mut().expect("joined").ip = Ipv4Addr::LOCALHOST;
        net.refresh_membership().expect("the refresh");
        assert_eq!(net.factory.reports, [started_on, Ipv4Addr::LOCALHOST]);

        net.factory.interfaces = VecDeque::from([Ok(("eth1".to_string(), ETH1))]);
        net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(net.factory.reports, [started_on, Ipv4Addr::LOCALHOST, ETH1]);
    }

    #[test]
    fn a_rejoin_at_opens_both_sockets_on_the_interface_carrying_the_address_239() {
        let dante = Ipv4Addr::new(10, 77, 7, 26);
        let mut sockets = ScriptedSockets::default();
        sockets.carrying.insert(dante, "enp2s0.70".to_string());
        let mut net = joined(sockets);
        let out = net.rejoin_at(dante).expect("rejoin_at");
        assert_eq!(
            out,
            RejoinOutcome {
                iface: "enp2s0.70".to_string(),
                ip: dante,
                changed: true,
                pinned_name: None,
            }
        );
        assert_eq!(net.interface(), Some(("enp2s0.70", dante)));
        let ports: Vec<(u16, Ipv4Addr)> = net.factory.opened.iter().map(|o| (o.0, o.1)).collect();
        assert_eq!(
            ports,
            vec![(319, ETH0), (320, ETH0), (319, dante), (320, dante)]
        );
    }

    #[test]
    fn a_rejoin_at_an_address_no_interface_carries_keeps_the_join_239() {
        let mut net = joined(ScriptedSockets::default());
        let err = net
            .rejoin_at(Ipv4Addr::new(10, 77, 7, 26))
            .expect_err("no interface carries it");
        assert!(format!("{err:#}").contains("no interface carries 10.77.7.26"));
        assert_eq!(net.interface(), Some(("eth0", ETH0)), "the old pair stays");
        assert_eq!(net.factory.opened.len(), 2, "nothing opened");
    }

    #[test]
    fn a_rejoin_at_whose_open_fails_leaves_no_sockets_239() {
        let dante = Ipv4Addr::new(10, 77, 7, 26);
        let mut sockets = ScriptedSockets::default();
        sockets.carrying.insert(dante, "enp2s0.70".to_string());
        let mut net = joined(sockets);
        net.factory.fail_port = Some(320);
        assert!(net.rejoin_at(dante).is_err());
        assert_eq!(
            net.interface(),
            None,
            "closed first, the new pair did not open"
        );
        assert_eq!(net.recv_packet().expect("recv"), None);
    }

    #[test]
    fn a_pinned_path_never_rejoins_at_another_address_239() {
        let dante = Ipv4Addr::new(10, 77, 7, 26);
        let mut sockets = ScriptedSockets::default();
        sockets.carrying.insert(dante, "enp2s0.70".to_string());
        let mut net = joined(sockets).pinned_to(Some("eth0".to_string()));
        assert!(net.rejoin_at(dante).is_err());
        assert_eq!(net.interface(), Some(("eth0", ETH0)));
    }

    /// dsync#258 (`library_acceptance`, 9 of 85 runs lost a sample): a Sync and its Follow_Up both
    /// arrive between the read of the event socket and the read of the general one. Handed out
    /// first, the Follow_Up has no Sync to belong to and the sample is lost.
    #[test]
    fn a_pair_that_arrives_between_the_two_reads_comes_out_sync_first_258() {
        use std::cell::RefCell;
        let event = RefCell::new(VecDeque::new());
        let mut held = None;
        let mut next = |arrives: bool| {
            next_message(
                &mut held,
                || Ok(event.borrow_mut().pop_front()),
                || {
                    Ok(arrives.then(|| {
                        event.borrow_mut().push_back("sync");
                        "follow_up"
                    }))
                },
            )
            .expect("no error")
        };
        assert_eq!(next(true), Some("sync"));
        assert_eq!(next(false), Some("follow_up"));
        assert_eq!(next(false), None);
    }

    /// dsync#258: the second look at the event socket fails: the message already read is not lost.
    #[test]
    fn a_failing_second_look_keeps_the_general_message_258() {
        let mut held = None;
        let mut looks = 0;
        let failed = next_message(
            &mut held,
            || {
                looks += 1;
                match looks {
                    1 => Ok(None),
                    _ => Err(anyhow!("the interface went down")),
                }
            },
            || Ok(Some("follow_up")),
        );
        assert!(failed.is_err());
        assert_eq!(
            next_message(&mut held, || Ok(None), || Ok(None)).expect("no error"),
            Some("follow_up")
        );
    }

    /// dsync#258: the network itself reads through [`next_message`]: a waiting Sync goes before the
    /// message held back for it.
    #[test]
    fn the_network_hands_out_a_waiting_sync_before_the_held_message_258() {
        let mut net = joined(ScriptedSockets::default());
        let event = addrs(&net)[0];
        let src = Some(Ipv4Addr::LOCALHOST);
        net.joined.as_mut().expect("joined").held =
            Some((b"fup".to_vec(), 3, SystemTime::now(), src));
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("sender");
        tx.send_to(b"sync", event).expect("send");
        std::thread::sleep(Duration::from_millis(50));
        let mut next = || net.recv_packet().expect("recv").map(|got| got.0);
        assert_eq!(next().as_deref(), Some(&b"sync"[..]));
        assert_eq!(next().as_deref(), Some(&b"fup"[..]));
        assert_eq!(next(), None);
    }

    /// dsync#258: what was read before a clock step is from the old time: a reset drops it too.
    #[test]
    fn a_reset_drops_the_held_message_258() {
        let mut net = joined(ScriptedSockets::default());
        net.joined.as_mut().expect("joined").held =
            Some((b"fup".to_vec(), 3, SystemTime::now(), None));
        net.reset().expect("reset");
        assert_eq!(net.recv_packet().expect("recv"), None);
    }

    #[test]
    fn reset_drains_both_sockets_112() {
        let mut net = joined(ScriptedSockets::default());
        let a = addrs(&net);
        let tx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("sender");
        tx.send_to(b"old sync", a[0]).expect("send");
        tx.send_to(b"old fup", a[1]).expect("send");
        std::thread::sleep(Duration::from_millis(20));
        net.reset().expect("reset");
        assert_eq!(net.recv_packet().expect("recv"), None);
    }

    #[test]
    fn a_rejoin_re_resolves_drops_both_sockets_first_and_joins_again_112() {
        let mut script = ScriptedSockets::default();
        script.interfaces.push_back(Ok(("eth1".to_string(), ETH1)));
        let mut net = joined(script);
        let old = addrs(&net);
        net.factory.released_before_open = old.clone();

        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(
            out,
            RejoinOutcome {
                iface: "eth1".to_string(),
                ip: ETH1,
                changed: true,
                pinned_name: None,
            }
        );
        assert_eq!(net.interface(), Some(("eth1", ETH1)));
        let ports: Vec<(u16, Ipv4Addr)> = net.factory.opened.iter().map(|o| (o.0, o.1)).collect();
        assert_eq!(
            ports,
            vec![(319, ETH0), (320, ETH0), (319, ETH1), (320, ETH1)],
            "the event and the general socket, joined again on the interface resolved NOW"
        );
        assert_eq!(
            net.factory.free_at_open[2..].to_vec(),
            vec![true, true],
            "both old sockets (and their membership) were closed BEFORE the new ones opened"
        );
        let new = addrs(&net);
        assert_eq!(
            round_trip(&mut net, new[2], b"sync").as_deref(),
            Some(&b"sync"[..])
        );
        assert_eq!(
            round_trip(&mut net, new[3], b"fup").as_deref(),
            Some(&b"fup"[..])
        );
    }

    #[test]
    fn a_rejoin_on_the_same_interface_still_recreates_the_sockets_and_reports_no_change_112() {
        // The 29.9.2026 strih-lx case: the USB NIC came back under the same name and IP, but as a
        // new netdev, and the old membership was gone with the old one.
        let mut script = ScriptedSockets::default();
        script.interfaces.push_back(Ok(("eth0".to_string(), ETH0)));
        let mut net = joined(script);
        net.factory.released_before_open = addrs(&net);
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(
            out,
            RejoinOutcome {
                iface: "eth0".to_string(),
                ip: ETH0,
                changed: false,
                pinned_name: None,
            }
        );
        assert_eq!(net.factory.opened.len(), 4, "two new sockets all the same");
        assert_eq!(
            net.factory.free_at_open[2..].to_vec(),
            vec![true, true],
            "the old pair was closed first"
        );
    }

    #[test]
    fn a_rejoin_that_cannot_resolve_an_interface_keeps_the_old_sockets_112() {
        let mut net = joined(ScriptedSockets::default()); // nothing scripted: resolve fails
        let old = addrs(&net);
        let err = net.rejoin(TrustedPtp::Silent).expect_err("no interface");
        assert!(
            err.to_string().contains("No suitable IPv4 interface"),
            "{err}"
        );
        assert_eq!(net.interface(), Some(("eth0", ETH0)), "still joined");
        assert_eq!(net.factory.opened.len(), 2, "nothing opened");
        assert!(
            !is_free(old[0]) && !is_free(old[1]),
            "the old pair is still open"
        );
        assert_eq!(
            round_trip(&mut net, old[0], b"sync").as_deref(),
            Some(&b"sync"[..])
        );
    }

    #[test]
    fn a_rejoin_that_cannot_open_leaves_no_sockets_until_the_next_attempt_112() {
        let mut script = ScriptedSockets::default();
        script.interfaces.push_back(Ok(("eth1".to_string(), ETH1)));
        script.interfaces.push_back(Ok(("eth1".to_string(), ETH1)));
        script.fail_port = Some(320);
        let mut net = joined_after_startup_failing_port(script);
        let old = addrs(&net);

        let err = net
            .rejoin(TrustedPtp::Silent)
            .expect_err("the general socket cannot open");
        assert!(err.to_string().contains("No such device"), "{err}");
        assert_eq!(net.interface(), None, "no sockets");
        assert_eq!(net.recv_packet().expect("recv"), None, "nothing to read");
        let after = addrs(&net);
        assert_eq!(
            after.len(),
            3,
            "the failed attempt opened only the event socket"
        );
        assert!(
            old.iter().all(|&a| is_free(a)) && is_free(after[2]),
            "the old pair and the failed attempt's event socket are all closed"
        );

        // The next attempt (on the controller's schedule) works.
        net.factory.fail_port = None;
        let out = net.rejoin(TrustedPtp::Silent).expect("the second re-join");
        assert!(
            out.changed,
            "compared with the last join that worked (eth0)"
        );
        assert_eq!(net.interface(), Some(("eth1", ETH1)));
        let new = addrs(&net);
        assert_eq!(
            round_trip(&mut net, new[4], b"fup").as_deref(),
            Some(&b"fup"[..])
        );
    }

    const TAILSCALE: Ipv4Addr = Ipv4Addr::new(100, 104, 8, 125);

    #[test]
    fn a_re_plugged_nic_that_kept_its_address_is_joined_before_the_listing_order_112() {
        // The USB NIC came back as a new netdev (a new, higher ifindex, here also a new name)
        // with its old address. The listing-ordered resolver would now answer tailscale0.
        let mut script = ScriptedSockets::default();
        script
            .interfaces
            .push_back(Ok(("tailscale0".to_string(), TAILSCALE)));
        script.carrying.insert(ETH0, "enx002427159965".to_string());
        let mut net = joined(script);
        hear_the_grandmaster(&mut net);

        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(
            out,
            RejoinOutcome {
                iface: "enx002427159965".to_string(),
                ip: ETH0,
                changed: true,
                pinned_name: None,
            },
            "joined again where PTP was last received, under the NIC's new name"
        );
        assert_eq!(net.factory.resolves, 0, "the resolver was not needed");
    }

    /// dsync#206: a startup whose open failed starts UNOPENED: nothing is received and nothing is
    /// open; the first re-join opens the pair on the interface the resolver answers (no home
    /// yet, dsync#230) through the same `open_pair`, and both sockets then receive.
    #[test]
    fn an_unopened_start_receives_nothing_and_the_first_rejoin_opens_it_206() {
        let mut script = ScriptedSockets::default();
        // The resolver answers the startup interface (dsync#230: an unopened start heard
        // nothing, so the re-join asks it).
        script.interfaces.push_back(Ok(("eth0".to_string(), ETH0)));
        let mut net = UdpPtpNetwork::unopened(script, "eth0".to_string(), ETH0);
        assert_eq!(net.interface(), None, "no sockets yet");
        assert!(net.recv_packet().expect("no error").is_none());
        assert!(net.factory.opened.is_empty());

        let out = net
            .rejoin(TrustedPtp::Silent)
            .expect("the first re-join opens it");
        assert_eq!(
            out,
            RejoinOutcome {
                iface: "eth0".to_string(),
                ip: ETH0,
                changed: false,
                pinned_name: None,
            },
            "the startup interface, no change claimed"
        );
        assert_eq!(net.interface(), Some(("eth0", ETH0)));
        let opened = addrs(&net);
        assert_eq!(opened.len(), 2, "the event and the general socket");
        for to in opened {
            assert_eq!(
                round_trip(&mut net, to, b"sync").as_deref(),
                Some(&b"sync"[..])
            );
        }
    }

    #[test]
    fn with_its_address_nowhere_the_re_join_falls_back_to_the_startup_resolver_112() {
        // A DHCP move: the old address is gone from every interface.
        let mut script = ScriptedSockets::default();
        script
            .interfaces
            .push_back(Ok(("enp2s0".to_string(), ETH1)));
        let mut net = joined(script);
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!((out.iface.as_str(), out.ip), ("enp2s0", ETH1));
        assert_eq!(net.factory.resolves, 1);
    }

    #[test]
    fn the_home_address_follows_the_join_that_received_ptp_112() {
        let mut script = ScriptedSockets::default();
        // 1st re-join: the NIC is still unplugged, the resolver answers tailscale0.
        script
            .interfaces
            .push_back(Ok(("tailscale0".to_string(), TAILSCALE)));
        let mut net = joined(script);
        hear_the_grandmaster(&mut net);
        net.rejoin(TrustedPtp::Silent).expect("the fallback join");
        assert_eq!(net.interface(), Some(("tailscale0", TAILSCALE)));

        // Nothing is received there, so the home is still eth0's address: once the NIC is back
        // (under a new name), the 2nd re-join goes there, not to tailscale0 again.
        net.factory
            .carrying
            .insert(TAILSCALE, "tailscale0".to_string());
        net.factory
            .carrying
            .insert(ETH0, "enx002427159965".to_string());
        net.rejoin(TrustedPtp::Silent).expect("the 2nd re-join");
        assert_eq!(net.interface(), Some(("enx002427159965", ETH0)));

        // A later move to eth1 that DOES receive PTP makes eth1's address the home.
        net.factory.carrying.clear();
        net.factory
            .interfaces
            .push_back(Ok(("eth1".to_string(), ETH1)));
        net.rejoin(TrustedPtp::Silent).expect("the 3rd re-join");
        let a = addrs(&net);
        let event = a[a.len() - 2];
        let sync = time_message();
        assert_eq!(
            round_trip(&mut net, event, &sync).as_deref(),
            Some(&sync[..])
        );
        net.factory.carrying.insert(ETH0, "eth0".to_string());
        net.factory
            .carrying
            .insert(ETH1, "eth1-renamed".to_string());
        net.rejoin(TrustedPtp::Silent).expect("the 4th re-join");
        assert_eq!(
            net.interface(),
            Some(("eth1-renamed", ETH1)),
            "the address PTP was last received on wins over the startup one"
        );
    }

    /// A PTPv1 Sync, 60 bytes: a time message.
    fn time_message() -> Vec<u8> {
        let mut buf = vec![0u8; 60];
        buf[1] = 0x01; // versionPTP = 1
        buf[32] = 0x00; // control = Sync
        buf
    }

    /// The grandmaster's time arrives on the current join (dsync#230: only that makes its
    /// address the home).
    fn hear_the_grandmaster(net: &mut UdpPtpNetwork<ScriptedSockets>) {
        let a = addrs(net);
        let event = a[a.len() - 2];
        let sync = time_message();
        assert_eq!(round_trip(net, event, &sync).as_deref(), Some(&sync[..]));
    }

    const WIFI: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 177);
    const DANTE: Ipv4Addr = Ipv4Addr::new(10, 77, 7, 109);

    /// dsync#230 (alex-nb, 11.12.2026): the Dante NIC had no routable IPv4 at the start, so the
    /// startup joined the Wi-Fi. No grandmaster was ever heard there, so it is no home: once the
    /// NIC has its lease, the re-join asks the resolver and joins it, instead of the Wi-Fi again.
    #[test]
    fn a_startup_join_that_never_heard_the_grandmaster_is_no_home_230() {
        let mut script = ScriptedSockets::default();
        script.carrying.insert(WIFI, "wlan0".to_string());
        script.carrying.insert(DANTE, "eth4".to_string());
        script.interfaces.push_back(Ok(("eth4".to_string(), DANTE)));
        let mut net = UdpPtpNetwork::join(script, "wlan0".to_string(), WIFI).expect("startup");

        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(
            (out.iface.as_str(), out.ip, out.changed),
            ("eth4", DANTE, true),
            "the interface the resolver answers now, not the never-heard startup one"
        );
        assert_eq!(net.factory.resolves, 1);

        // Once the grandmaster is heard on the Dante NIC, it is the home.
        hear_the_grandmaster(&mut net);
        net.factory
            .interfaces
            .push_back(Ok(("wlan0".to_string(), WIFI)));
        net.rejoin(TrustedPtp::Silent).expect("the 2nd re-join");
        assert_eq!(net.interface(), Some(("eth4", DANTE)));
    }

    #[test]
    fn a_stray_datagram_on_a_fallback_join_never_moves_the_home_112() {
        // The NIC is unplugged, the re-join falls back to tailscale0, and something that is not
        // the grandmaster's time reaches the socket there (the sockets bind INADDR_ANY:319/320):
        // a runt, another follower's Delay_Req. The home must stay eth0's address, or every later
        // re-join would stay on tailscale0.
        let mut script = ScriptedSockets::default();
        script
            .interfaces
            .push_back(Ok(("tailscale0".to_string(), TAILSCALE)));
        let mut net = joined(script);
        hear_the_grandmaster(&mut net);
        net.rejoin(TrustedPtp::Silent).expect("the fallback join");
        let a = addrs(&net);
        let event = a[a.len() - 2];
        let mut delay_req = time_message();
        delay_req[32] = 0x01;
        for stray in [vec![0x10], delay_req] {
            assert_eq!(
                round_trip(&mut net, event, &stray).as_deref(),
                Some(&stray[..]),
                "delivered like any datagram"
            );
        }

        net.factory
            .carrying
            .insert(TAILSCALE, "tailscale0".to_string());
        net.factory
            .carrying
            .insert(ETH0, "enx002427159965".to_string());
        net.rejoin(TrustedPtp::Silent).expect("the 2nd re-join");
        assert_eq!(
            net.interface(),
            Some(("enx002427159965", ETH0)),
            "the home is still where PTP was last received"
        );
    }

    const RIG: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 204);
    const USB: Ipv4Addr = Ipv4Addr::new(10, 77, 7, 204);

    /// stream-snv on 1.11.2026: pinned to the rig NIC `enp56s0`, the USB NIC listed first.
    fn pinned_rig(script: ScriptedSockets) -> UdpPtpNetwork<ScriptedSockets> {
        UdpPtpNetwork::join(script, "enp56s0".to_string(), RIG)
            .expect("the startup join")
            .pinned_to(Some("enp56s0".to_string()))
    }

    #[test]
    fn a_pinned_rejoin_joins_only_the_pinned_nic_never_the_home_or_the_resolver_131() {
        let mut script = ScriptedSockets::default();
        script
            .interfaces
            .push_back(Ok(("enx00e04c680185".to_string(), USB)));
        script.carrying.insert(USB, "enx00e04c680185".to_string());
        // DHCP gave the rig NIC a new address: the pin follows the NIC, not the address.
        let new_rig = Ipv4Addr::new(10, 77, 9, 214);
        script
            .pinned
            .insert("enp56s0".to_string(), PinnedLookup::Ready(new_rig));
        let mut net = pinned_rig(script);
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(
            out,
            RejoinOutcome {
                iface: "enp56s0".to_string(),
                ip: new_rig,
                changed: true,
                pinned_name: Some("enp56s0".to_string()),
            }
        );
        assert_eq!(
            net.factory.resolves, 0,
            "the listing-order resolver is never asked"
        );
    }

    #[test]
    fn a_missing_pinned_nic_keeps_the_old_sockets_and_names_it_131() {
        let mut script = ScriptedSockets::default();
        // A resolver that WOULD answer another NIC: it must not be used.
        script
            .interfaces
            .push_back(Ok(("enx00e04c680185".to_string(), USB)));
        let mut net = pinned_rig(script);
        let old = addrs(&net);
        let err = net
            .rejoin(TrustedPtp::Silent)
            .expect_err("the pinned NIC is gone");
        assert_eq!(
            err.downcast_ref::<PinnedInterfaceUnavailable>(),
            Some(&PinnedInterfaceUnavailable {
                name: "enp56s0".to_string(),
                missing: true
            })
        );
        assert_eq!(net.interface(), Some(("enp56s0", RIG)), "nothing closed");
        assert_eq!(net.factory.opened.len(), 2, "nothing opened elsewhere");
        assert!(!is_free(old[0]) && !is_free(old[1]));
        assert_eq!(net.factory.resolves, 0);
    }

    #[test]
    fn a_pinned_nic_without_ipv4_is_waited_for_then_joined_131() {
        let mut script = ScriptedSockets::default();
        script
            .pinned
            .insert("enp56s0".to_string(), PinnedLookup::NoIpv4);
        let mut net = pinned_rig(script);
        let err = net.rejoin(TrustedPtp::Silent).expect_err("no IPv4 yet");
        assert_eq!(
            err.downcast_ref::<PinnedInterfaceUnavailable>()
                .map(|p| p.missing),
            Some(false)
        );
        assert_eq!(net.factory.opened.len(), 2);

        net.factory
            .pinned
            .insert("enp56s0".to_string(), PinnedLookup::Ready(RIG));
        net.factory.released_before_open = addrs(&net);
        let out = net
            .rejoin(TrustedPtp::Silent)
            .expect("the NIC has its address");
        assert_eq!(
            (out.iface.as_str(), out.ip, out.changed),
            ("enp56s0", RIG, false)
        );
        assert_eq!(net.factory.free_at_open[2..].to_vec(), vec![true, true]);
    }

    /// The startup join works; only later opens fail on the scripted port.
    fn joined_after_startup_failing_port(
        mut script: ScriptedSockets,
    ) -> UdpPtpNetwork<ScriptedSockets> {
        let fail = script.fail_port.take();
        let mut net = joined(script);
        net.factory.fail_port = fail;
        net
    }

    /// dsync#212: a cambox with both onboard ports listed, joined at startup on `enp3s0`.
    fn pinned_cambox(script: ScriptedSockets) -> UdpPtpNetwork<ScriptedSockets> {
        UdpPtpNetwork::join(script, "enp3s0".to_string(), RIG)
            .expect("the startup join")
            .pinned_to(Some("enp1s0,enp3s0".to_string()))
    }

    #[test]
    fn a_pinned_list_rejoins_the_listed_nic_the_cable_moved_to_212() {
        let mut script = ScriptedSockets::default();
        // A resolver that WOULD answer an unlisted NIC: it must not be used.
        script.interfaces.push_back(Ok(("wg0".to_string(), USB)));
        script
            .pinned
            .insert("enp3s0".to_string(), PinnedLookup::NoIpv4);
        script
            .pinned
            .insert("enp1s0".to_string(), PinnedLookup::Ready(RIG));
        let mut net = pinned_cambox(script);
        let out = net
            .rejoin(TrustedPtp::Silent)
            .expect("the cable is in enp1s0 now");
        assert_eq!(
            (out.iface.as_str(), out.ip, out.changed),
            ("enp1s0", RIG, true)
        );
        assert_eq!(net.interface(), Some(("enp1s0", RIG)));

        // ... and back.
        net.factory
            .pinned
            .insert("enp1s0".to_string(), PinnedLookup::NoIpv4);
        net.factory
            .pinned
            .insert("enp3s0".to_string(), PinnedLookup::Ready(RIG));
        let out = net
            .rejoin(TrustedPtp::Silent)
            .expect("the cable is back in enp3s0");
        assert_eq!(
            (out.iface.as_str(), out.ip, out.changed),
            ("enp3s0", RIG, true)
        );

        // Neither port has an address: a typed error naming the list, nothing closed.
        net.factory
            .pinned
            .insert("enp3s0".to_string(), PinnedLookup::NoIpv4);
        let opened = net.factory.opened.len();
        let err = net
            .rejoin(TrustedPtp::Silent)
            .expect_err("no listed NIC has an IPv4");
        assert_eq!(
            err.downcast_ref::<PinnedInterfaceUnavailable>(),
            Some(&PinnedInterfaceUnavailable {
                name: "enp1s0,enp3s0".to_string(),
                missing: false
            })
        );
        assert_eq!(net.interface(), Some(("enp3s0", RIG)), "nothing closed");
        assert_eq!(net.factory.opened.len(), opened);
        assert_eq!(net.factory.resolves, 0, "never the listing-order resolver");
    }

    #[test]
    fn when_both_listed_nics_keep_an_ipv4_a_stale_rejoin_tries_the_other_one_212() {
        // A static address stays on a port without carrier: re-joining the silent port for
        // ever would be the 19.11 outage again, so each stale re-join moves on in the list.
        let other = Ipv4Addr::new(10, 77, 9, 134);
        let mut script = ScriptedSockets::default();
        script
            .pinned
            .insert("enp1s0".to_string(), PinnedLookup::Ready(other));
        script
            .pinned
            .insert("enp3s0".to_string(), PinnedLookup::Ready(RIG));
        let mut net = pinned_cambox(script);
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!((out.iface.as_str(), out.ip), ("enp1s0", other));
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!((out.iface.as_str(), out.ip), ("enp3s0", RIG));
    }

    /// dsync#215: the joined listed port carries a FOREIGN grandmaster (a PTPv1 GM the
    /// controller's `gm_allowlist` drops), the trusted one is on the other listed port. The
    /// controller is stale (no ALLOWED time message), so its re-join must move on to the other
    /// port; a foreign GM's time messages never hold the list on the joined one.
    #[test]
    fn a_foreign_grandmaster_on_the_joined_port_never_holds_a_stale_rejoin_there_215() {
        let other = Ipv4Addr::new(10, 77, 9, 134);
        let mut script = ScriptedSockets::default();
        script
            .pinned
            .insert("enp1s0".to_string(), PinnedLookup::Ready(other));
        script
            .pinned
            .insert("enp3s0".to_string(), PinnedLookup::Ready(RIG));
        let mut net = pinned_cambox(script);
        let a = addrs(&net);
        // The foreign grandmaster's Sync arrives on the joined port (the controller drops it).
        assert!(round_trip(&mut net, a[0], &time_message()).is_some());
        // The controller's stale re-join (the trusted grandmaster is silent here).
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!(
            (out.iface.as_str(), out.ip),
            ("enp1s0", other),
            "the trusted grandmaster is on the other listed port"
        );
    }

    /// Review round 1 (#191 + #212): PTP still arrives on the joined port (its link-local
    /// address became routable): the re-join stays on it, never hops to the other listed port.
    #[test]
    fn a_pinned_list_rejoin_while_ptp_flows_stays_on_the_joined_nic_212() {
        let other = Ipv4Addr::new(10, 77, 9, 134);
        let mut script = ScriptedSockets::default();
        script
            .pinned
            .insert("enp1s0".to_string(), PinnedLookup::Ready(other));
        script
            .pinned
            .insert("enp3s0".to_string(), PinnedLookup::Ready(RIG));
        let mut net = pinned_cambox(script);
        let a = addrs(&net);
        assert!(round_trip(&mut net, a[0], &time_message()).is_some());
        let out = net.rejoin(TrustedPtp::Flowing).expect("the re-join");
        assert_eq!((out.iface.as_str(), out.ip), ("enp3s0", RIG));
        // The trusted grandmaster went silent: a later re-join moves on.
        let out = net.rejoin(TrustedPtp::Silent).expect("the re-join");
        assert_eq!((out.iface.as_str(), out.ip), ("enp1s0", other));
    }
}
