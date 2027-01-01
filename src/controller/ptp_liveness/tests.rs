//! dsync#112 — the controller wiring of the PTP re-join and of the honest `/status` while PTP
//! is stale. The schedule itself is proven in `crate::ptp_rejoin`, the Linux socket re-create in
//! `crate::net_linux`, and the fleet date offset across a loss + re-acquire on the master in
//! `controller/date_sync/rejoin_tests.rs`.

use super::*;
use crate::clock::MockSystemClock;
use crate::traits::{MockNtpSource, MockPtpNetwork, RejoinOutcome, TrustedPtp};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU32, Ordering};

struct QuietNotifier;

impl ClockAlarmNotifier for QuietNotifier {
    fn notify(&self, _title: &str, _message: &str) {}
}

type TestController = PtpController<MockSystemClock, MockPtpNetwork, MockNtpSource>;

const GM: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 184);

/// A controller on `net` with a clock mock that has NO expectation: a clock or servo touch
/// anywhere in these tests panics it.
fn controller(net: MockPtpNetwork) -> (TestController, Arc<RwLock<SyncStatus>>) {
    let status = Arc::new(RwLock::new(SyncStatus::default()));
    let mut c = PtpController::new(
        MockSystemClock::new(),
        net,
        MockNtpSource::new(),
        status.clone(),
        SystemConfig::default(),
    );
    // Never touch a real desktop bus from a unit test.
    c.clock_alarm_notifier = Box::new(QuietNotifier);
    (c, status)
}

fn eth0() -> RejoinOutcome {
    RejoinOutcome {
        iface: "enx002427159965".to_string(),
        ip: Ipv4Addr::new(10, 77, 9, 202),
        changed: false,
        pinned_name: None,
    }
}

/// A network whose re-joins succeed and are counted. Every one is a STALE re-join (dsync#215:
/// the controller tells the backend the trusted grandmaster is silent).
fn counting_network(count: Arc<AtomicU32>) -> MockPtpNetwork {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |trusted| {
        assert_eq!(trusted, TrustedPtp::Silent, "a stale re-join");
        count.fetch_add(1, Ordering::SeqCst);
        Ok(eth0())
    });
    net
}

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// A 60-byte PTPv1 datagram with the given control byte (0 Sync, 1 Delay_Req, 2 Follow_Up).
fn ptp_packet(control: u8) -> Vec<u8> {
    let mut buf = vec![0u8; 60];
    buf[1] = 1; // versionPTP = 1 (a u16 at 0..2, #129)
    buf[32] = control;
    buf
}

/// The packets stopped `secs` ago. An `Instant` cannot be moved forward, so the receive history is
/// re-written instead: the last allowed packet came `secs` ago, and none after it (the loop only
/// ever records arrivals in time order).
fn went_quiet(c: &mut TestController, secs: u64) {
    let last = Instant::now() - Duration::from_secs(secs);
    c.ptp_liveness.rx = crate::ptp_rejoin::RxWindow::new();
    c.note_allowed_ptp_packet(last);
}

#[test]
fn packets_stop_then_one_rejoin_at_ten_seconds_then_the_backoff_112() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _st) = controller(counting_network(count.clone()));
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    let n = |c: &AtomicU32| c.load(Ordering::SeqCst);

    c.maybe_rejoin_ptp(t0 + ms(10_000));
    assert_eq!(n(&count), 0, "not stale at exactly 10 s");
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    assert_eq!(n(&count), 1, "one re-join once PTP is stale");
    c.maybe_rejoin_ptp(t0 + ms(10_600));
    c.maybe_rejoin_ptp(t0 + ms(40_499));
    assert_eq!(n(&count), 1, "the next one waits 30 s");
    // 10.5, then +30, +60, +120, then every 300 s.
    for (at, want) in [
        (40_500, 2),
        (100_499, 2),
        (100_500, 3),
        (220_499, 3),
        (220_500, 4),
        (520_499, 4),
        (520_500, 5),
        (820_500, 6),
    ] {
        c.maybe_rejoin_ptp(t0 + ms(at));
        assert_eq!(n(&count), want, "at {at} ms");
    }
    assert_eq!(c.ptp_liveness.schedule.attempts(), 6);
}

#[test]
fn an_allowed_packet_restarts_the_schedule_112() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _st) = controller(counting_network(count.clone()));
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    for at in [10_500, 40_500, 100_500] {
        c.maybe_rejoin_ptp(t0 + ms(at));
    }
    assert_eq!(count.load(Ordering::SeqCst), 3);

    // The re-join worked: a packet at 150 s. The next silence is re-joined 10 s after it,
    // not after the 120 s the old one had reached.
    c.note_allowed_ptp_packet(t0 + ms(150_000));
    assert_eq!(c.ptp_liveness.schedule.attempts(), 0);
    c.maybe_rejoin_ptp(t0 + ms(159_000));
    assert_eq!(count.load(Ordering::SeqCst), 3);
    c.maybe_rejoin_ptp(t0 + ms(160_500));
    assert_eq!(count.load(Ordering::SeqCst), 4);
}

#[test]
fn the_loop_rejoins_before_it_receives_and_a_received_packet_resets_the_schedule_112() {
    let count = Arc::new(AtomicU32::new(0));
    let mut net = counting_network(count.clone());
    // A dead Npcap handle: every receive fails. The re-join must still come.
    net.expect_recv_packet().times(2).returning(|| {
        Err(anyhow::anyhow!(
            "Npcap recv error: PacketReceivePacket failed"
        ))
    });
    net.expect_recv_packet()
        .times(1)
        .returning(|| Ok(Some((ptp_packet(0), 60, SystemTime::now(), Some(GM)))));
    net.expect_recv_packet().returning(|| Ok(None));
    let (mut c, st) = controller(net);
    c.last_ptp_packet = Instant::now() - Duration::from_secs(PTP_TIMEOUT_SECS + 5);

    assert!(c.process_loop_iteration().is_err(), "the receive failed");
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "re-joined before the receive"
    );
    assert!(c.process_loop_iteration().is_err());
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "the backoff holds the next one"
    );
    {
        let st = st.read().expect("status");
        assert_eq!(
            st.rejoin.attempts, 1,
            "published at once, not at the next tick"
        );
        assert_eq!(st.rejoin.last_iface.as_deref(), Some("enx002427159965"));
        assert_eq!(st.rejoin.last_ip, Some(Ipv4Addr::new(10, 77, 9, 202)));
        assert!(st.rejoin.last_ts.is_some());
        assert_eq!(st.rejoin.last_error, None);
    }

    // The new handle delivers an allowed packet: the schedule starts from scratch and the
    // packet is counted.
    c.process_loop_iteration().expect("a packet");
    assert_eq!(c.ptp_liveness.schedule.attempts(), 0);
    c.update_shared_status();
    let st = st.read().expect("status");
    assert_eq!(st.last_ptp_rx_age_s, Some(0));
    assert!((st.ptp_rx_pps - 0.1).abs() < 1e-9, "1 packet / 10 s");
}

#[test]
fn a_failed_rejoin_is_published_and_retried_on_the_schedule_never_fatal_112() {
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(anyhow::anyhow!("No suitable IPv4 interface found"))
        } else {
            Ok(eth0())
        }
    });
    let (mut c, st) = controller(net);
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);

    c.maybe_rejoin_ptp(t0 + ms(10_500));
    {
        let st = st.read().expect("status");
        assert_eq!(st.rejoin.attempts, 1);
        assert_eq!(
            st.rejoin.last_error.as_deref(),
            Some("No suitable IPv4 interface found")
        );
        assert_eq!(st.rejoin.last_iface, None);
    }
    c.maybe_rejoin_ptp(t0 + ms(40_000));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a failure keeps the backoff"
    );
    c.maybe_rejoin_ptp(t0 + ms(40_500));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let st = st.read().expect("status");
    assert_eq!(st.rejoin.attempts, 2);
    assert_eq!(st.rejoin.last_error, None);
    assert_eq!(st.rejoin.last_iface.as_deref(), Some("enx002427159965"));
}

#[test]
fn while_ptp_is_stale_status_is_not_locked_and_lock_returns_with_the_packets_112() {
    // The dev1 / imag / strih-lx case: locked, then no PTP packet — /status kept LOCK for days.
    let (mut c, st) = controller(MockPtpNetwork::new());
    c.rate.is_locked = true;
    c.rate.in_nano_mode = true;
    c.clock_settled = true;
    // dsync#146: the reported lock is the phase lock's, within the bound (its offline edge
    // then holds the learned frequency: one clock write).
    c.lock_reported_for_test();
    c.clock.expect_adjust_frequency().returning(|_| Ok(()));
    c.last_phase_offset_ns = 168_910_742;
    c.current_sync_source_ip = Some(GM);
    c.note_allowed_ptp_packet(Instant::now());
    c.tick_status();
    {
        let st = st.read().expect("status");
        assert!(st.is_locked);
        assert_eq!(st.mode, "NANO");
        assert!(st.settled);
    }

    // The grandmaster goes quiet: the offline edge, then the 10 s status tick (which used to
    // write LOCK straight back over the edge's "NTP-only").
    went_quiet(&mut c, PTP_TIMEOUT_SECS + 2);
    c.check_ptp_status();
    c.tick_status();
    {
        let st = st.read().expect("status");
        assert!(!st.is_locked, "no PTP packet for 12 s is not a lock");
        assert_eq!(st.mode, "NTP-only");
        assert!(!st.settled);
        assert_eq!(
            st.offset_ns, 168_910_742,
            "the last offset is kept, flagged by its age"
        );
        assert!(st.last_ptp_rx_age_s >= Some(PTP_TIMEOUT_SECS + 2));
        assert_eq!(st.ptp_rx_pps, 0.0);
        assert_eq!(st.gm_source_ip, Some(GM), "the last grandmaster heard");
        assert!(st.clock_alarm.active, "and the alarm says why");
    }

    // The packets come back: settled again at once; the reported LOCK (dsync#146) once the
    // phase lock has re-engaged and is within the bound again — no service restart.
    c.note_allowed_ptp_packet(Instant::now());
    c.check_ptp_status();
    c.tick_status();
    {
        let st = st.read().expect("status");
        assert!(
            !st.is_locked,
            "the offline edge cleared [41]: re-validated first"
        );
        assert!(st.settled);
    }
    c.lock_reported_for_test();
    c.tick_status();
    let st = st.read().expect("status");
    assert!(st.is_locked);
    assert_eq!(st.mode, "NANO");
    assert!(st.settled);
    assert_eq!(st.last_ptp_rx_age_s, Some(0));
}

#[test]
fn a_node_that_never_heard_ptp_reports_no_packet_age_112() {
    let (c, st) = controller(MockPtpNetwork::new());
    c.update_shared_status();
    let st = st.read().expect("status");
    assert_eq!(
        st.last_ptp_rx_age_s, None,
        "none since start, never a fresh 0"
    );
    assert_eq!(st.ptp_rx_pps, 0.0);
    assert_eq!(st.rejoin, crate::ptp_rejoin::RejoinStatus::default());
}

#[test]
fn the_receive_rate_counts_allowed_packets_only_112() {
    // 20 allowed packets over the last 10 s, and a foreign flood the allowlist drops.
    let mut net = MockPtpNetwork::new();
    net.expect_recv_packet().times(50).returning(|| {
        Ok(Some((
            vec![0x10],
            1,
            SystemTime::now(),
            Some(Ipv4Addr::new(10, 77, 9, 138)),
        )))
    });
    net.expect_recv_packet().returning(|| Ok(None));
    let status = Arc::new(RwLock::new(SyncStatus::default()));
    let mut config = SystemConfig::default();
    config.gm_allowlist = vec!["10.77.9.184".to_string()];
    let mut c = PtpController::new(
        MockSystemClock::new(),
        net,
        MockNtpSource::new(),
        status.clone(),
        config,
    );
    c.clock_alarm_notifier = Box::new(QuietNotifier);
    let now = Instant::now();
    for i in 0..20u64 {
        c.note_allowed_ptp_packet(now - ms(9_500 - i * 500));
    }
    for _ in 0..50 {
        c.process_loop_iteration()
            .expect("a dropped packet is no error");
    }
    c.update_shared_status();
    let st = status.read().expect("status");
    assert!(
        (st.ptp_rx_pps - 2.0).abs() < 1e-9,
        "20 allowed packets / 10 s, the 50 foreign ones not counted: {}",
        st.ptp_rx_pps
    );
    assert_eq!(st.last_ptp_rx_age_s, Some(0));
}

#[test]
fn only_a_sync_or_follow_up_is_ptp_liveness_not_a_runt_or_a_delay_req_112() {
    // The grandmaster is gone, but other traffic from an allowed source still reaches 319/320
    // (an empty allowlist allows every source): a runt datagram and another follower's
    // Delay_Req. Neither is the grandmaster's time, so PTP stays stale and the re-join goes on.
    let count = Arc::new(AtomicU32::new(0));
    let mut net = counting_network(count.clone());
    net.expect_recv_packet()
        .times(1)
        .returning(|| Ok(Some((vec![0x10, 0x02], 2, SystemTime::now(), Some(GM)))));
    net.expect_recv_packet()
        .times(1)
        .returning(|| Ok(Some((ptp_packet(1), 60, SystemTime::now(), Some(GM)))));
    net.expect_recv_packet().returning(|| Ok(None));
    let (mut c, _st) = controller(net);
    let quiet_since = Instant::now() - Duration::from_secs(PTP_TIMEOUT_SECS + 5);
    c.last_ptp_packet = quiet_since;

    c.process_loop_iteration().expect("a runt is no error");
    c.process_loop_iteration().expect("a Delay_Req is no error");
    assert_eq!(
        c.last_ptp_packet, quiet_since,
        "neither refreshed PTP liveness"
    );
    assert_eq!(
        c.ptp_liveness.schedule.attempts(),
        1,
        "and neither restarted the re-join schedule"
    );
    assert!(c.ptp_stale_at(Instant::now()));
    assert_eq!(
        c.ptp_liveness.rx.age_s(Instant::now()),
        None,
        "nothing counted"
    );
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "the re-join schedule runs on"
    );
}

#[test]
fn a_follow_up_from_the_grandmaster_is_ptp_liveness_112() {
    let mut net = MockPtpNetwork::new();
    net.expect_recv_packet()
        .times(1)
        .returning(|| Ok(Some((ptp_packet(2), 60, SystemTime::now(), Some(GM)))));
    net.expect_recv_packet().returning(|| Ok(None));
    let (mut c, _st) = controller(net);
    let before = Instant::now() - Duration::from_secs(5);
    c.last_ptp_packet = before;
    c.process_loop_iteration().expect("a Follow_Up");
    assert!(
        c.last_ptp_packet > before,
        "the Follow_Up refreshed PTP liveness"
    );
    assert_eq!(c.ptp_liveness.rx.age_s(Instant::now()), Some(0));
}

#[test]
fn a_followers_delay_req_neither_names_the_grandmaster_nor_clears_the_drop_count_112() {
    // A restricting allowlist on the rig subnet. A foreign grandmaster's Sync is dropped (the
    // drop count says so), then another rig follower's Delay_Req arrives from an allowed address.
    // It is not the grandmaster: `gm_source_ip` must not name it, and the "present but blocked
    // by gm_allowlist" evidence must survive it.
    let foreign: Ipv4Addr = Ipv4Addr::new(10, 77, 7, 109);
    let follower: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 50);
    let mut net = MockPtpNetwork::new();
    net.expect_recv_packet()
        .times(1)
        .returning(move || Ok(Some((ptp_packet(0), 60, SystemTime::now(), Some(foreign)))));
    net.expect_recv_packet()
        .times(1)
        .returning(move || Ok(Some((ptp_packet(1), 60, SystemTime::now(), Some(follower)))));
    net.expect_recv_packet().returning(|| Ok(None));
    let status = Arc::new(RwLock::new(SyncStatus::default()));
    let mut config = SystemConfig::default();
    config.gm_allowlist = vec!["10.77.9.0/24".to_string()];
    let mut c = PtpController::new(
        MockSystemClock::new(),
        net,
        MockNtpSource::new(),
        status,
        config,
    );
    c.clock_alarm_notifier = Box::new(QuietNotifier);
    c.process_loop_iteration().expect("a dropped Sync");
    c.process_loop_iteration().expect("a follower's Delay_Req");
    assert_eq!(c.gm_dropped_since_accepted, 1);
    assert_eq!(c.current_sync_source_ip, None);
}

/// dsync#131: a network whose pinned interface `enp56s0` is missing for the first `down`
/// re-joins, then back (`eth0()` stands for the joined NIC).
fn pinned_network(down: u32, calls: Arc<AtomicU32>, missing: bool) -> MockPtpNetwork {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |_| {
        if calls.fetch_add(1, Ordering::SeqCst) < down {
            Err(crate::net::PinnedInterfaceUnavailable {
                name: "enp56s0".to_string(),
                missing,
            }
            .into())
        } else {
            Ok(eth0())
        }
    });
    net
}

#[test]
fn a_missing_pinned_interface_names_the_nic_in_the_clock_alarm_131() {
    let calls = Arc::new(AtomicU32::new(0));
    let (mut c, st) = controller(pinned_network(1, calls.clone(), true));
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        c.sample_clock_health().lost_reason().as_deref(),
        Some("PTP interface enp56s0 is missing"),
        "the alarm names the pinned NIC, ahead of the generic PTP-stale reason"
    );
    c.evaluate_clock_alarm();
    {
        let st = st.read().expect("status");
        assert!(st.clock_alarm.active);
        assert_eq!(st.clock_alarm.reason, "PTP interface enp56s0 is missing");
        assert!(st
            .rejoin
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("never another NIC"));
    }

    // The NIC is back: the next look (5 s later, not the 30 s backoff) joins it and clears the
    // interface reason.
    c.maybe_rejoin_ptp(t0 + ms(15_500));
    assert_eq!(calls.load(Ordering::SeqCst), 2, "looked again after 5 s");
    assert_eq!(c.ptp_liveness.interface_problem, None);
    let st = st.read().expect("status");
    assert_eq!(st.ptp_interface.as_deref(), Some("enx002427159965"));
    assert_eq!(st.ptp_interface_ip.as_deref(), Some("10.77.9.202"));
}

#[test]
fn a_pinned_interface_without_ipv4_is_looked_at_every_five_seconds_131() {
    let calls = Arc::new(AtomicU32::new(0));
    let (mut c, _st) = controller(pinned_network(u32::MAX, calls.clone(), false));
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    assert_eq!(
        c.sample_clock_health().lost_reason().as_deref(),
        Some("PTP interface enp56s0 has no IPv4 address")
    );
    c.maybe_rejoin_ptp(t0 + ms(15_499));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "not before 5 s");
    for (at, want) in [(15_500, 2), (20_500, 3), (25_499, 3), (25_500, 4)] {
        c.maybe_rejoin_ptp(t0 + ms(at));
        assert_eq!(calls.load(Ordering::SeqCst), want, "at {at} ms");
    }
}

#[test]
fn an_unpinned_rejoin_failure_keeps_the_backoff_and_names_no_interface_131() {
    // Only the typed pinned error speeds the re-join up and becomes the alarm's reason.
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Err(anyhow::anyhow!("No suitable IPv4 interface found"))
    });
    let (mut c, _st) = controller(net);
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    c.maybe_rejoin_ptp(t0 + ms(15_500));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the 30 s backoff");
    assert_eq!(c.ptp_liveness.interface_problem, None);
}

#[test]
fn the_startup_join_is_published_with_the_pin_131() {
    let (mut c, st) = controller(MockPtpNetwork::new());
    c.set_ptp_interface(
        Some("enp56s0".to_string()),
        "enp56s0",
        Ipv4Addr::new(10, 77, 9, 204),
    );
    let st = st.read().expect("status");
    assert_eq!(st.ptp_interface_configured.as_deref(), Some("enp56s0"));
    assert_eq!(st.ptp_interface.as_deref(), Some("enp56s0"));
    assert_eq!(st.ptp_interface_ip.as_deref(), Some("10.77.9.204"));
}

#[test]
fn a_config_fallback_keeps_the_clock_alarm_active_and_is_published_116() {
    use crate::config::file::{ConfigState, LOADED_FROM_DEFAULTS, LOADED_FROM_FILE};
    let (mut c, st) = controller(MockPtpNetwork::new());
    c.set_config_state(ConfigState {
        loaded_from: LOADED_FROM_DEFAULTS.to_string(),
        error: Some("not JSON: expected value at line 1 column 1".to_string()),
    });
    c.evaluate_clock_alarm();
    {
        let st = st.read().expect("status");
        assert_eq!(
            st.config_state.as_ref().map(|s| s.loaded_from.as_str()),
            Some("defaults")
        );
        assert!(st.clock_alarm.active);
        assert!(
            st.clock_alarm.reason.contains("running defaults"),
            "{}",
            st.clock_alarm.reason
        );
    }
    // The node's own file: no config reason.
    c.set_config_state(ConfigState {
        loaded_from: LOADED_FROM_FILE.to_string(),
        error: None,
    });
    assert_eq!(c.sample_clock_health().config_problem, None);
}

#[test]
fn any_rejoin_failure_of_a_pinned_node_names_the_nic_and_is_retried_fast_131() {
    // The pinned NIC is up, but the join itself fails (Windows: no Npcap device carries its
    // address yet): still that NIC's fault, never another NIC, looked at again in 5 s.
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Err(anyhow::anyhow!("no Npcap device carries 10.77.9.204"))
    });
    let (mut c, _st) = controller(net);
    c.set_ptp_interface(
        Some("enp56s0".to_string()),
        "enp56s0",
        Ipv4Addr::new(10, 77, 9, 204),
    );
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    assert_eq!(
        c.sample_clock_health().lost_reason().as_deref(),
        Some("PTP interface enp56s0 could not be joined: no Npcap device carries 10.77.9.204")
    );
    c.maybe_rejoin_ptp(t0 + ms(15_500));
    assert_eq!(calls.load(Ordering::SeqCst), 2, "5 s, not the 30 s backoff");
}

#[test]
fn a_pinned_wait_logs_warn_on_a_changed_reason_and_every_sixtieth_look_131() {
    use log::Level::{Debug, Warn};
    assert_eq!(pinned_wait_log_level(2, false), Debug, "the 2nd fast look");
    assert_eq!(pinned_wait_log_level(59, false), Debug);
    assert_eq!(pinned_wait_log_level(60, false), Warn, "every 60th (5 min)");
    assert_eq!(pinned_wait_log_level(120, false), Warn);
    assert_eq!(pinned_wait_log_level(7, true), Warn, "a changed reason");
}

// --- dsync#191: a pinned NIC opened on its APIPA address moves to the DHCP address ---

const APIPA: Ipv4Addr = Ipv4Addr::new(169, 254, 39, 11);
const DHCP: Ipv4Addr = Ipv4Addr::new(10, 77, 7, 108);

/// A network whose re-joins succeed on the DHCP address of `Ethernet` and are counted. Every
/// one is the #191 leave while PTP flows (dsync#215: the trusted grandmaster flows).
fn dhcp_network(count: Arc<AtomicU32>) -> MockPtpNetwork {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |trusted| {
        assert_eq!(
            trusted,
            TrustedPtp::Flowing,
            "the link-local leave while PTP flows"
        );
        count.fetch_add(1, Ordering::SeqCst);
        Ok(RejoinOutcome {
            iface: "Ethernet".to_string(),
            ip: DHCP,
            changed: true,
            pinned_name: None,
        })
    });
    net
}

/// The NIC lookups of the APIPA→DHCP boot: link-local for the first two looks, then DHCP.
static APIPA_THEN_DHCP_LOOKS: AtomicU32 = AtomicU32::new(0);
fn apipa_then_dhcp(name: &str) -> crate::net::PinnedLookup {
    assert_eq!(name, "Ethernet", "only the pinned NIC is looked at");
    if APIPA_THEN_DHCP_LOOKS.fetch_add(1, Ordering::SeqCst) < 2 {
        crate::net::PinnedLookup::LinkLocalOnly(APIPA)
    } else {
        crate::net::PinnedLookup::Ready(DHCP)
    }
}

fn link_local_forever(_name: &str) -> crate::net::PinnedLookup {
    crate::net::PinnedLookup::LinkLocalOnly(APIPA)
}

fn never_looked_at(name: &str) -> crate::net::PinnedLookup {
    panic!("the NIC {name} must not be looked at");
}

/// PTP flows (an allowed packet at `t`), joined on `ip` of the pinned `Ethernet`.
fn joined(c: &mut TestController, pinned: bool, ip: Ipv4Addr, t: Instant) {
    c.set_ptp_interface(pinned.then(|| "Ethernet".to_string()), "Ethernet", ip);
    c.note_allowed_ptp_packet(t);
}

#[test]
fn an_apipa_join_moves_to_the_dhcp_address_once_it_appears_191() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, st) = controller(dhcp_network(count.clone()));
    c.ptp_liveness.pinned_lookup = Some(apipa_then_dhcp);
    let t0 = Instant::now();
    joined(&mut c, true, APIPA, t0);
    // Looks every 5 s: link-local, link-local, then DHCP -> one re-join, while PTP is NOT stale.
    for (at, rejoins) in [(0, 0), (4_999, 0), (5_000, 0), (9_000, 0), (10_000, 1)] {
        c.note_allowed_ptp_packet(t0 + ms(at));
        c.maybe_leave_link_local(t0 + ms(at));
        assert_eq!(count.load(Ordering::SeqCst), rejoins, "at {at} ms");
    }
    assert_eq!(
        APIPA_THEN_DHCP_LOOKS.load(Ordering::SeqCst),
        3,
        "a look every 5 s only"
    );
    {
        let st = st.read().expect("status");
        assert_eq!(st.ptp_interface_ip.as_deref(), Some("10.77.7.108"));
        assert_eq!(st.rejoin.last_ip, Some(DHCP));
    }
    // Joined on the routable address now: never looked at again.
    c.ptp_liveness.pinned_lookup = Some(never_looked_at);
    for at in [15_000, 60_000] {
        c.note_allowed_ptp_packet(t0 + ms(at));
        c.maybe_leave_link_local(t0 + ms(at));
    }
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn a_segment_without_dhcp_stays_on_its_link_local_address_191() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _st) = controller(dhcp_network(count.clone()));
    c.ptp_liveness.pinned_lookup = Some(link_local_forever);
    let t0 = Instant::now();
    joined(&mut c, true, APIPA, t0);
    for at in (0..120_000).step_by(1_000) {
        c.note_allowed_ptp_packet(t0 + ms(at));
        c.maybe_leave_link_local(t0 + ms(at));
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn a_routable_or_unpinned_join_is_never_looked_at_191() {
    let count = Arc::new(AtomicU32::new(0));
    let t0 = Instant::now();
    for (pinned, ip) in [(true, DHCP), (false, APIPA)] {
        let (mut c, _st) = controller(dhcp_network(count.clone()));
        c.ptp_liveness.pinned_lookup = Some(never_looked_at);
        joined(&mut c, pinned, ip, t0);
        c.maybe_leave_link_local(t0 + ms(5_000));
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn a_stale_link_local_join_is_left_to_the_stale_rejoin_191() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _st) = controller(dhcp_network(count.clone()));
    c.ptp_liveness.pinned_lookup = Some(never_looked_at);
    c.set_ptp_interface(Some("Ethernet".to_string()), "Ethernet", APIPA);
    went_quiet(&mut c, 30);
    c.maybe_leave_link_local(Instant::now());
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// dsync#206 (mbc-snv, 19.11.2026 01:53): the startup could not open the receive path (Npcap
/// listed only the loopback device). The loop runs with none: the clock alarm names why, the #112
/// re-join opens it on its unpinned schedule (10 s, then 30 s ...), and the alarm reason ends with
/// the join.
#[test]
fn a_receive_path_not_open_at_start_is_named_and_opened_by_the_rejoin_206() {
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(anyhow::anyhow!(
                "Interface '{{CC545DEA-6E37-4FF6-A98E-0297BB71B85A}}' not found. Available: \
                 [NPF_Loopback]"
            ))
        } else {
            Ok(eth0())
        }
    });
    let (mut c, st) = controller(net);
    let t0 = Instant::now();
    c.last_ptp_packet = t0;
    c.set_ptp_interface(None, "Ethernet 3", Ipv4Addr::new(10, 77, 7, 232));
    c.note_ptp_not_open(
        "Interface '{CC545DEA-6E37-4FF6-A98E-0297BB71B85A}' not found. Available: [NPF_Loopback]",
    );
    let reason = c.sample_clock_health().lost_reason().unwrap_or_default();
    assert!(
        reason.contains("not open") && reason.contains("CC545DEA"),
        "the alarm names the missing device: {reason:?}"
    );
    {
        let st = st.read().expect("status");
        assert_eq!(st.ptp_interface, None, "nothing is joined");
        assert_eq!(st.ptp_interface_ip, None);
    }
    c.maybe_rejoin_ptp(t0 + ms(9_500));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "not before 10 s");
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the first attempt at 10 s");
    let reason = c.sample_clock_health().lost_reason().unwrap_or_default();
    assert!(reason.contains("CC545DEA"), "still named: {reason:?}");
    c.maybe_rejoin_ptp(t0 + ms(15_500));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the unpinned 30 s backoff, not 5 s"
    );
    assert_eq!(
        c.ptp_liveness.interface_problem, None,
        "no pinned-NIC reason"
    );
    c.maybe_rejoin_ptp(t0 + ms(40_600));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the second attempt 30 s later"
    );
    let reason = c.sample_clock_health().lost_reason().unwrap_or_default();
    assert!(!reason.contains("not open"), "joined: {reason:?}");
    let st = st.read().expect("status");
    assert_eq!(st.ptp_interface.as_deref(), Some("enx002427159965"));
}

/// dsync#212 — a pinned list is published as a list, the joined listed name with it, and a
/// re-join onto the other listed port moves both `ptp_interface` and `ptp_interface_name`.
#[test]
fn a_pinned_list_and_the_listed_nic_joined_are_published_212() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().returning(|_| {
        Ok(RejoinOutcome {
            iface: "enp1s0".to_string(),
            ip: Ipv4Addr::new(10, 77, 9, 133),
            changed: true,
            pinned_name: Some("enp1s0".to_string()),
        })
    });
    let (mut c, st) = controller(net);
    c.set_ptp_interface(
        Some("enp1s0,enp3s0".to_string()),
        "enp3s0",
        Ipv4Addr::new(10, 77, 9, 133),
    );
    c.set_ptp_interface_name(Some("enp3s0".to_string()));
    {
        let st = st.read().expect("status");
        assert_eq!(
            st.ptp_interface_configured.as_deref(),
            Some("enp1s0,enp3s0")
        );
        assert_eq!(
            st.interfaces_configured,
            Some(vec!["enp1s0".to_string(), "enp3s0".to_string()])
        );
        assert_eq!(st.ptp_interface_name.as_deref(), Some("enp3s0"));
    }
    // The cable moved: PTP goes stale on enp3s0 and the re-join lands on enp1s0.
    let t0 = Instant::now();
    c.note_allowed_ptp_packet(t0);
    c.maybe_rejoin_ptp(t0 + ms(10_500));
    let st = st.read().expect("status");
    assert_eq!(st.ptp_interface.as_deref(), Some("enp1s0"));
    assert_eq!(st.ptp_interface_name.as_deref(), Some("enp1s0"));
    assert_eq!(st.ptp_interface_ip.as_deref(), Some("10.77.9.133"));
}

/// dsync#212 — an unpinned node publishes no list and no listed name.
#[test]
fn an_unpinned_node_publishes_no_interface_list_212() {
    let (mut c, st) = controller(MockPtpNetwork::new());
    c.set_ptp_interface(None, "eth0", Ipv4Addr::new(10, 77, 9, 1));
    c.set_ptp_interface_name(None);
    let st = st.read().expect("status");
    assert_eq!(st.interfaces_configured, None);
    assert_eq!(st.ptp_interface_name, None);
}

/// Review round 1 (#191 + #212): PTP flows on the listed port `enp3s0` with a link-local
/// address; the OTHER listed port has a routable one (a static address without carrier). That is
/// no reason to leave: only the joined listed NIC is looked at.
#[test]
fn a_link_local_join_of_a_list_looks_only_at_the_joined_nic_212() {
    fn look(name: &str) -> crate::net::PinnedLookup {
        match name {
            "enp1s0" => crate::net::PinnedLookup::Ready(DHCP),
            "enp3s0" => crate::net::PinnedLookup::LinkLocalOnly(APIPA),
            other => panic!("looked at {other:?}, not a listed NIC"),
        }
    }
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _st) = controller(dhcp_network(count.clone()));
    c.ptp_liveness.pinned_lookup = Some(look);
    c.set_ptp_interface(Some("enp1s0,enp3s0".to_string()), "enp3s0", APIPA);
    c.set_ptp_interface_name(Some("enp3s0".to_string()));
    let t0 = Instant::now();
    for at in (0..60_000).step_by(1_000) {
        c.note_allowed_ptp_packet(t0 + ms(at));
        c.maybe_leave_link_local(t0 + ms(at));
    }
    assert_eq!(count.load(Ordering::SeqCst), 0, "never re-joined");
}

/// dsync#215 — the controller, which owns the `gm_allowlist`, tells the backend whether the
/// TRUSTED grandmaster still flows on the join: a foreign grandmaster's packets (dropped by the
/// allowlist) keep the node stale, and the stale re-join says `Silent`, so a pinned list moves
/// on to the port the trusted grandmaster is on. The #191 link-local leave says `Flowing`.
#[test]
fn the_rejoin_names_the_trusted_grandmaster_silent_when_only_a_foreign_one_sends_215() {
    let seen: Arc<std::sync::Mutex<Vec<TrustedPtp>>> = Arc::default();
    let log = seen.clone();
    let mut net = MockPtpNetwork::new();
    // A foreign grandmaster's Sync, every loop iteration.
    net.expect_recv_packet().returning(|| {
        Ok(Some((
            ptp_packet(0),
            60,
            SystemTime::now(),
            Some(Ipv4Addr::new(10, 77, 7, 109)),
        )))
    });
    net.expect_rejoin().returning(move |trusted| {
        log.lock().expect("log").push(trusted);
        Ok(RejoinOutcome {
            iface: "enp1s0".to_string(),
            ip: DHCP,
            changed: true,
            pinned_name: Some("enp1s0".to_string()),
        })
    });
    let mut cfg = SystemConfig::default();
    cfg.gm_allowlist = vec![GM.to_string()];
    let status = Arc::new(RwLock::new(SyncStatus::default()));
    let mut c = PtpController::new(
        MockSystemClock::new(),
        net,
        MockNtpSource::new(),
        status,
        cfg,
    );
    c.clock_alarm_notifier = Box::new(QuietNotifier);
    c.set_ptp_interface(Some("enp1s0,enp3s0".to_string()), "enp3s0", DHCP);
    c.set_ptp_interface_name(Some("enp3s0".to_string()));
    went_quiet(&mut c, 30);
    // The loop receives the foreign Sync: dropped, so still stale; the re-join is due.
    c.process_loop_iteration().expect("the iteration");
    assert!(
        c.ptp_stale_at(Instant::now()),
        "a foreign GM is no PTP liveness"
    );
    assert_eq!(*seen.lock().expect("log"), vec![TrustedPtp::Silent]);
}

/// dsync#226: strih-pp's two legs (`enp5s0f1` 10.77.8.0/23, `enp5s0f1.70` 10.77.7.0/24).
fn strih_pp_prefix(ip: Ipv4Addr) -> Option<u8> {
    match ip.octets() {
        [10, 77, 8, _] | [10, 77, 9, _] => Some(23),
        [10, 77, 7, _] => Some(24),
        _ => None,
    }
}

#[test]
fn a_grandmaster_off_the_pinned_nics_subnet_is_published_and_a_rejoin_on_its_leg_clears_it_226() {
    let leader = Ipv4Addr::new(10, 77, 7, 200);
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin().times(1).returning(|_| {
        Ok(RejoinOutcome {
            iface: "enp5s0f1.70".to_string(),
            ip: Ipv4Addr::new(10, 77, 7, 202),
            changed: true,
            pinned_name: Some("enp5s0f1.70".to_string()),
        })
    });
    let (mut c, st) = controller(net);
    c.ptp_liveness.prefix_lookup = Some(strih_pp_prefix);
    c.set_ptp_interface(
        Some("enp5s0f1".to_string()),
        "enp5s0f1",
        Ipv4Addr::new(10, 77, 8, 202),
    );
    let t0 = Instant::now();
    // No grandmaster heard yet: nothing to judge.
    c.check_gm_subnet(t0);
    assert_eq!(st.read().expect("status").gm_on_pinned_subnet, None);

    c.current_sync_source_ip = Some(leader);
    c.check_gm_subnet(t0);
    assert_eq!(st.read().expect("status").gm_on_pinned_subnet, Some(false));
    assert!(
        c.ptp_liveness.gm_subnet.observe(t0, Some(false)).is_none(),
        "warned once"
    );

    // The re-join lands on the leader's leg: on the subnet.
    let epoch_s = 0;
    let outcome = c
        .network
        .rejoin(crate::traits::TrustedPtp::Silent)
        .expect("rejoin");
    c.note_rejoined(&outcome, epoch_s);
    c.check_gm_subnet(t0);
    assert_eq!(st.read().expect("status").gm_on_pinned_subnet, Some(true));
}

#[test]
fn an_unpinned_node_publishes_no_subnet_verdict_226() {
    let (mut c, st) = controller(MockPtpNetwork::new());
    c.ptp_liveness.prefix_lookup = Some(strih_pp_prefix);
    c.set_ptp_interface(None, "enp5s0f1", Ipv4Addr::new(10, 77, 8, 202));
    c.current_sync_source_ip = Some(Ipv4Addr::new(10, 77, 7, 200));
    c.check_gm_subnet(Instant::now());
    assert_eq!(st.read().expect("status").gm_on_pinned_subnet, None);
}

/// dsync#235: while PTP flows the membership is re-sent every minute (no querier = the switch
/// forgets it in 260 s); never while stale, where the re-join joins.
#[test]
fn the_membership_is_re_sent_every_minute_while_ptp_flows_235() {
    let refreshes = Arc::new(AtomicU32::new(0));
    let mut net = MockPtpNetwork::new();
    let r = refreshes.clone();
    net.expect_refresh_membership().returning(move || {
        r.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let (mut c, _st) = controller(net);
    let t0 = Instant::now();
    c.ptp_liveness.membership = crate::ptp_rejoin::MembershipRefresh::new(t0);
    let n = || refreshes.load(Ordering::SeqCst);
    for s in [1, 30, 59] {
        c.note_allowed_ptp_packet(t0 + Duration::from_secs(s));
        c.maybe_refresh_membership(t0 + Duration::from_secs(s));
    }
    assert_eq!(n(), 0, "not within the first minute");
    c.note_allowed_ptp_packet(t0 + Duration::from_secs(60));
    c.maybe_refresh_membership(t0 + Duration::from_secs(60));
    assert_eq!(n(), 1, "re-sent at a minute");
    c.maybe_refresh_membership(t0 + Duration::from_secs(61));
    assert_eq!(n(), 1);
    // PTP stale from 70 s on: nothing re-sent (the re-join joins).
    c.maybe_refresh_membership(t0 + Duration::from_secs(125));
    assert_eq!(n(), 1, "never while stale");
}

/// dsync#235 (review): a failed refresh is tried again after 5 s, never on every iteration and
/// never only a whole period later (a failed join may have left the group dropped).
#[test]
fn a_failed_membership_refresh_is_tried_again_after_five_seconds_235() {
    let calls = Arc::new(AtomicU32::new(0));
    let mut net = MockPtpNetwork::new();
    let c2 = calls.clone();
    net.expect_refresh_membership().returning(move || {
        c2.fetch_add(1, Ordering::SeqCst);
        Err(anyhow::anyhow!("join failed"))
    });
    let (mut c, _st) = controller(net);
    let t0 = Instant::now();
    c.ptp_liveness.membership = crate::ptp_rejoin::MembershipRefresh::new(t0);
    let n = || calls.load(Ordering::SeqCst);
    for ms_at in [60_000u64, 60_100, 62_000, 64_999] {
        c.note_allowed_ptp_packet(t0 + ms(ms_at));
        c.maybe_refresh_membership(t0 + ms(ms_at));
    }
    assert_eq!(n(), 1, "no tight retry");
    c.note_allowed_ptp_packet(t0 + ms(65_000));
    c.maybe_refresh_membership(t0 + ms(65_000));
    assert_eq!(n(), 2, "retried after 5 s");
}

/// dsync#239 — songs-snv's NICs (layout A, one Realtek NIC): LAN untagged, Dante on VLAN 70.
fn songs_snv_nets() -> Vec<(Ipv4Addr, u8)> {
    vec![
        (Ipv4Addr::new(10, 77, 9, 26), 23),
        (Ipv4Addr::new(10, 77, 7, 26), 24),
    ]
}

fn songs_snv_prefix(ip: Ipv4Addr) -> Option<u8> {
    songs_snv_nets()
        .into_iter()
        .find(|(a, _)| *a == ip)
        .map(|(_, p)| p)
}

const SNV_GM: Ipv4Addr = Ipv4Addr::new(10, 77, 7, 104);
const SONGS_LAN: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 26);
const SONGS_DANTE: Ipv4Addr = Ipv4Addr::new(10, 77, 7, 26);

/// An unpinned controller joined on songs-snv's LAN address, hearing the SNV grandmaster now.
fn songs_snv(net: MockPtpNetwork) -> (TestController, Arc<RwLock<SyncStatus>>) {
    let (mut c, st) = controller(net);
    c.ptp_liveness.prefix_lookup = Some(songs_snv_prefix);
    c.ptp_liveness.nets_lookup = Some(songs_snv_nets);
    c.set_ptp_interface(None, "\\Device\\NPF_{LAN}", SONGS_LAN);
    c.followed_gm_ip = Some(SNV_GM);
    c.last_ptp_packet = Instant::now();
    (c, st)
}

fn dante_outcome() -> RejoinOutcome {
    RejoinOutcome {
        iface: "\\Device\\NPF_{DANTE70}".to_string(),
        ip: SONGS_DANTE,
        changed: true,
        pinned_name: None,
    }
}

#[test]
fn an_unpinned_node_re_joins_on_the_nic_of_its_grandmasters_subnet_239() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at()
        .withf(|ip| *ip == SONGS_DANTE)
        .times(1)
        .returning(|_| Ok(dante_outcome()));
    let (mut c, st) = songs_snv(net);
    let t0 = c.last_ptp_packet;
    c.maybe_follow_gm_subnet(t0);
    assert_eq!(c.ptp_liveness.joined_ip, Some(SONGS_DANTE));
    assert_eq!(
        st.read().expect("status").ptp_interface_ip.as_deref(),
        Some("10.77.7.26")
    );
    // On the grandmaster's subnet now: never again (the mock allows one call).
    for s in 1..120 {
        c.last_ptp_packet = t0 + Duration::from_secs(s);
        c.maybe_follow_gm_subnet(t0 + Duration::from_secs(s));
    }
}

#[test]
fn a_pinned_node_never_follows_the_grandmasters_subnet_239() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().times(0);
    let (mut c, _st) = songs_snv(net);
    c.set_ptp_interface(
        Some("Ethernet".to_string()),
        "\\Device\\NPF_{LAN}",
        SONGS_LAN,
    );
    c.maybe_follow_gm_subnet(c.last_ptp_packet);
}

#[test]
fn a_stale_node_or_one_on_the_subnet_or_without_a_grandmaster_stays_239() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().times(0);
    let (mut c, _st) = songs_snv(net);
    let t0 = c.last_ptp_packet;
    // PTP stale: the #112 re-join owns that.
    c.maybe_follow_gm_subnet(t0 + Duration::from_secs(PTP_TIMEOUT_SECS + 5));
    // No grandmaster followed.
    c.followed_gm_ip = None;
    c.maybe_follow_gm_subnet(t0);
    // A grandmaster on the joined (LAN) subnet.
    c.followed_gm_ip = Some(Ipv4Addr::new(10, 77, 8, 1));
    c.maybe_follow_gm_subnet(t0);
    // A grandmaster no local NIC is on.
    c.followed_gm_ip = Some(Ipv4Addr::new(192, 168, 50, 1));
    c.maybe_follow_gm_subnet(t0);
    // Another sender of time messages (a secondary port, a PTPv2 clock) is not the followed
    // grandmaster: it never pulls the node anywhere.
    c.followed_gm_ip = None;
    c.current_sync_source_ip = Some(SNV_GM);
    c.maybe_follow_gm_subnet(t0);
}

#[test]
fn a_failed_follow_is_tried_again_after_thirty_seconds_239() {
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().returning(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Err(anyhow::anyhow!("no Npcap device carries 10.77.7.26"))
    });
    let (mut c, _st) = songs_snv(net);
    let t0 = c.last_ptp_packet;
    for s in 0..=60 {
        c.last_ptp_packet = t0 + Duration::from_secs(s);
        c.maybe_follow_gm_subnet(t0 + Duration::from_secs(s));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3, "at 0, 30 and 60 s");
    assert_eq!(
        c.ptp_liveness.joined_ip,
        Some(SONGS_LAN),
        "a failure keeps the join"
    );
}

#[test]
fn a_move_that_hears_nothing_is_never_repeated_239() {
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().returning(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(dante_outcome())
    });
    net.expect_rejoin().returning(|_| {
        Ok(RejoinOutcome {
            iface: "\\Device\\NPF_{LAN}".to_string(),
            ip: SONGS_LAN,
            changed: true,
            pinned_name: None,
        })
    });
    let (mut c, _st) = songs_snv(net);
    let t0 = c.last_ptp_packet;
    c.maybe_follow_gm_subnet(t0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Nothing heard on the Dante NIC: PTP goes stale, the #112 re-join takes the LAN back.
    let stale = t0 + Duration::from_secs(PTP_TIMEOUT_SECS + 1);
    c.maybe_follow_gm_subnet(stale);
    assert_eq!(c.ptp_liveness.gm_follow_refused.len(), 1);
    assert_eq!(c.ptp_liveness.gm_follow_refused[0].ip, SONGS_DANTE);
    assert_eq!(c.ptp_liveness.gm_follow_refused[0].failures, 1);
    let outcome = c
        .network
        .rejoin(crate::traits::TrustedPtp::Silent)
        .expect("rejoin");
    c.note_rejoined(&outcome, 0);
    // PTP flows again on the LAN (flooding): not moved to the deaf NIC within its 10 min.
    for s in 20..590 {
        let at = t0 + Duration::from_secs(s);
        c.last_ptp_packet = at;
        c.maybe_follow_gm_subnet(at);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_move_that_hears_ptp_is_kept_and_its_measurement_restarts_239() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at()
        .times(1)
        .returning(|_| Ok(dante_outcome()));
    let (mut c, _st) = songs_snv(net);
    let t0 = c.last_ptp_packet;
    c.rate.last_offset_us = Some(5.0);
    c.pending_syncs.insert(
        7,
        PendingSync {
            rx_time_sys: SystemTime::now(),
            source_uuid: [0; 6],
            source_port: 1,
        },
    );
    c.maybe_follow_gm_subnet(t0);
    assert!(
        c.pending_syncs.is_empty(),
        "a LAN Sync never pairs with a Dante Follow_Up"
    );
    assert_eq!(c.rate.last_offset_us, None, "no rate across two paths");
    // A time message on the Dante NIC: the move is confirmed.
    c.last_ptp_packet = t0 + Duration::from_secs(1);
    c.maybe_follow_gm_subnet(t0 + Duration::from_secs(1));
    assert!(c.ptp_liveness.gm_follow_pending.is_none());
    assert!(c.ptp_liveness.gm_follow_refused.is_empty());
}

#[test]
fn an_unknown_joined_prefix_still_finds_the_grandmasters_nic_239() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at()
        .withf(|ip| *ip == SONGS_DANTE)
        .times(1)
        .returning(|_| Ok(dante_outcome()));
    let (mut c, _st) = songs_snv(net);
    // The OS did not list the joined address's prefix: no pure on-subnet answer.
    c.ptp_liveness.joined_subnet = None;
    c.maybe_follow_gm_subnet(c.last_ptp_packet);
    assert_eq!(c.ptp_liveness.joined_ip, Some(SONGS_DANTE));
}

#[test]
fn no_nic_on_the_grandmasters_subnet_is_warned_once_and_looked_at_every_thirty_seconds_239() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().times(0);
    let (mut c, _st) = songs_snv(net);
    c.followed_gm_ip = Some(Ipv4Addr::new(192, 168, 50, 1));
    let t0 = c.last_ptp_packet;
    c.maybe_follow_gm_subnet(t0);
    assert_eq!(
        c.ptp_liveness.gm_follow_none_warned,
        Some(Ipv4Addr::new(192, 168, 50, 1))
    );
    assert_eq!(c.ptp_liveness.gm_follow_look, Some(t0));
    c.last_ptp_packet = t0 + Duration::from_secs(10);
    c.maybe_follow_gm_subnet(t0 + Duration::from_secs(10));
    assert_eq!(c.ptp_liveness.gm_follow_look, Some(t0), "not before 30 s");
}

#[test]
fn a_nic_deaf_once_is_tried_again_after_its_backoff_and_kept_when_it_hears_239() {
    let calls = Arc::new(AtomicU32::new(0));
    let seen = calls.clone();
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().returning(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Ok(dante_outcome())
    });
    let (mut c, _st) = songs_snv(net);
    let t0 = c.last_ptp_packet;
    c.maybe_follow_gm_subnet(t0);
    // Deaf: refused (the #112 re-join back to the LAN is modelled by the joined address).
    c.maybe_follow_gm_subnet(t0 + Duration::from_secs(PTP_TIMEOUT_SECS + 1));
    c.set_ptp_interface(None, "\\Device\\NPF_{LAN}", SONGS_LAN);
    let back = t0 + Duration::from_secs(20);
    c.last_ptp_packet = back;
    c.maybe_follow_gm_subnet(back);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "refused for 10 min");
    // After the backoff it is tried again, and this time it hears PTP: kept.
    let later = t0 + Duration::from_secs(PTP_TIMEOUT_SECS + 1) + GM_FOLLOW_REFUSE_FIRST;
    c.last_ptp_packet = later;
    c.maybe_follow_gm_subnet(later);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    c.last_ptp_packet = later + Duration::from_secs(1);
    c.maybe_follow_gm_subnet(later + Duration::from_secs(1));
    assert!(c.ptp_liveness.gm_follow_pending.is_none());
    assert_eq!(c.ptp_liveness.joined_ip, Some(SONGS_DANTE));
    assert!(
        c.ptp_liveness.gm_follow_refused.is_empty(),
        "a success resets the failure count"
    );
}

#[test]
fn the_deaf_nic_backoff_doubles_to_two_hours_239() {
    assert_eq!(refuse_for(1), Duration::from_secs(600));
    assert_eq!(refuse_for(2), Duration::from_secs(1200));
    assert_eq!(refuse_for(3), Duration::from_secs(2400));
    assert_eq!(refuse_for(4), Duration::from_secs(4800));
    assert_eq!(refuse_for(5), GM_FOLLOW_REFUSE_MAX);
    assert_eq!(refuse_for(40), GM_FOLLOW_REFUSE_MAX);
}

#[test]
fn the_offline_edge_forgets_the_followed_grandmaster_239() {
    let (mut c, _st) = controller(MockPtpNetwork::new());
    c.followed_gm_ip = Some(SNV_GM);
    c.on_ptp_offline_edge();
    assert_eq!(c.followed_gm_ip, None);
}

/// dsync#243 — SNV's grandmaster also sends from its LAN port.
const SNV_GM_LAN: Ipv4Addr = Ipv4Addr::new(10, 77, 9, 10);

#[test]
fn a_grandmaster_on_the_joined_lan_is_never_called_off_the_subnet_243() {
    let mut net = MockPtpNetwork::new();
    net.expect_rejoin_at().times(0);
    let (mut c, _st) = songs_snv(net);
    // The prefix was not known at the join; the listing knows it now.
    c.ptp_liveness.joined_subnet = None;
    c.followed_gm_ip = Some(SNV_GM_LAN);
    c.maybe_follow_gm_subnet(c.last_ptp_packet);
    assert_eq!(
        c.ptp_liveness.gm_follow_none_warned, None,
        "10.77.9.10 is on 10.77.9.26/23"
    );
}

/// One look of `c` at `now`, until the listing thread's answer is taken.
fn look(c: &mut TestController, now: Instant) {
    c.note_interface_choice(now);
    let started = Instant::now();
    while c.ptp_liveness.choice_rx.is_some() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "no listing came"
        );
        std::thread::sleep(Duration::from_millis(1));
        c.note_interface_choice(now);
    }
}

/// The published alternatives after one look of `c`.
fn alternatives(c: &mut TestController, st: &Arc<RwLock<SyncStatus>>) -> Option<Vec<String>> {
    c.ptp_liveness.choice_look = None;
    look(c, c.last_ptp_packet);
    st.read()
        .expect("status")
        .ptp_interface_alternatives
        .clone()
}

#[test]
fn an_unpinned_node_with_two_rig_networks_names_the_other_one_243() {
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(songs_snv_nets);
    assert_eq!(
        alternatives(&mut c, &st),
        Some(vec!["10.77.7.26".to_string()])
    );
    // It names what PTP is NOT read on, also after a move to the Dante card.
    c.note_rejoined(&dante_outcome(), 0);
    assert_eq!(
        alternatives(&mut c, &st),
        Some(vec!["10.77.9.26".to_string()])
    );
    // Not joined: nothing was chosen.
    c.note_ptp_not_open("no Npcap device");
    assert_eq!(alternatives(&mut c, &st), None);
}

#[test]
fn a_set_interface_leaves_no_choice_open_243() {
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(songs_snv_nets);
    assert!(alternatives(&mut c, &st).is_some());
    c.set_ptp_interface(
        Some("Ethernet".to_string()),
        "\\Device\\NPF_{LAN}",
        SONGS_LAN,
    );
    assert_eq!(alternatives(&mut c, &st), None);
}

#[test]
fn an_allowlist_is_a_choice_only_when_it_names_the_joined_network_243() {
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(songs_snv_nets);
    // Joined on the LAN (the Linux and Winsock paths do not pick by the allowlist). The exact
    // one names the Dante network; the broad one covers both and prefers Dante's longer prefix.
    for entry in ["10.77.7.0/24", "10.77.0.0/16"] {
        c.gm_allowlist = crate::gm_filter::GmAllowlist::parse(&[entry.to_string()]);
        c.set_ptp_interface(None, "lan", SONGS_LAN);
        assert_eq!(
            alternatives(&mut c, &st),
            Some(vec!["10.77.7.26".to_string()]),
            "{entry}, joined on the LAN"
        );
        c.note_rejoined(&dante_outcome(), 0);
        assert_eq!(alternatives(&mut c, &st), None, "{entry}, joined on Dante");
    }
    // Two equal networks: the allowlist decides nothing.
    c.ptp_liveness.rig_nets_lookup = Some(|| vec![(SONGS_LAN, 24), (SONGS_DANTE, 24)]);
    assert_eq!(
        alternatives(&mut c, &st),
        Some(vec!["10.77.9.26".to_string()])
    );
}

#[test]
fn a_joined_card_that_is_no_rig_card_names_the_rig_cards_243() {
    let docker = Ipv4Addr::new(172, 17, 0, 1);
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(songs_snv_nets);
    c.set_ptp_interface(None, "docker0", docker);
    assert_eq!(
        alternatives(&mut c, &st),
        Some(vec!["10.77.9.26".to_string(), "10.77.7.26".to_string()])
    );
    // The joined card without a link leaves the listing: the answer does not flap.
    c.set_ptp_interface(None, "lan", SONGS_LAN);
    let before = alternatives(&mut c, &st);
    c.ptp_liveness.rig_nets_lookup = Some(|| vec![(SONGS_DANTE, 24)]);
    assert_eq!(alternatives(&mut c, &st), before);
}

#[test]
fn one_rig_network_is_no_choice_243() {
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(|| vec![(SONGS_LAN, 23)]);
    assert_eq!(alternatives(&mut c, &st), None);
    // A second address on the same network is the same network.
    c.ptp_liveness.rig_nets_lookup =
        Some(|| vec![(SONGS_LAN, 23), (Ipv4Addr::new(10, 77, 8, 44), 23)]);
    assert_eq!(alternatives(&mut c, &st), None);
}

#[test]
fn the_networks_are_listed_at_most_every_thirty_seconds_243() {
    static LOOKS: AtomicU32 = AtomicU32::new(0);
    fn counted() -> Vec<(Ipv4Addr, u8)> {
        LOOKS.fetch_add(1, Ordering::SeqCst);
        songs_snv_nets()
    }
    let (mut c, _st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(counted);
    let t0 = Instant::now();
    for s in 0..=60 {
        look(&mut c, t0 + Duration::from_secs(s));
    }
    assert_eq!(LOOKS.load(Ordering::SeqCst), 3, "at 0, 30 and 60 s");
}

#[test]
fn an_allowlist_on_the_joined_network_with_two_addresses_is_a_choice_243() {
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(|| {
        vec![
            (SONGS_LAN, 23),
            (Ipv4Addr::new(10, 77, 9, 27), 23),
            (SONGS_DANTE, 24),
        ]
    });
    c.gm_allowlist = crate::gm_filter::GmAllowlist::parse(&["10.77.9.0/24".to_string()]);
    assert_eq!(alternatives(&mut c, &st), None);
}

#[test]
fn a_listing_that_hangs_leaves_no_answer_about_another_card_243() {
    let (mut c, st) = songs_snv(MockPtpNetwork::new());
    c.ptp_liveness.rig_nets_lookup = Some(songs_snv_nets);
    assert!(alternatives(&mut c, &st).is_some());
    // The next listing never answers.
    let (_tx, rx) = std::sync::mpsc::channel();
    let t0 = Instant::now();
    c.ptp_liveness.choice_look = Some((t0, SONGS_LAN));
    c.ptp_liveness.choice_rx = Some(rx);
    c.note_interface_choice(t0);
    assert_eq!(c.ptp_liveness.alternatives, vec![SONGS_DANTE]);
    // Joined on Dante meanwhile: "PTP could also be read on 10.77.7.26" would be nonsense.
    c.note_rejoined(&dante_outcome(), 0);
    c.note_interface_choice(t0 + Duration::from_secs(1));
    assert_eq!(st.read().expect("status").ptp_interface_alternatives, None);
    assert!(!c.ptp_liveness.choice_slow_warned);
    c.note_interface_choice(t0 + Duration::from_secs(30));
    assert!(c.ptp_liveness.choice_slow_warned);
}

thread_local! {
    /// What the start-up choice takes now (dsync#260); a test changes it.
    static CARD: std::cell::Cell<Option<Ipv4Addr>> = const { std::cell::Cell::new(None) };
}

/// An unpinned node joined on a bridge, before its Dante card had an address. Its network refuses
/// a plain `rejoin`: that goes home, to the card where ANY grandmaster was heard, also one the
/// `gm_allowlist` drops. The first `failures` joins at the card's address fail.
fn joined_before_its_card(count: Arc<AtomicU32>, failures: u32) -> (TestController, Ipv4Addr) {
    let bridge = Ipv4Addr::new(172, 17, 0, 1);
    let mut net = MockPtpNetwork::new();
    net.expect_recv_packet().returning(|| Ok(None));
    net.expect_rejoin_at().returning(move |ip| {
        assert_eq!(ip, eth0().ip, "the card that was found");
        if count.fetch_add(1, Ordering::SeqCst) < failures {
            return Err(anyhow::anyhow!("cannot assign requested address"));
        }
        Ok(eth0())
    });
    let (mut c, _st) = controller(net);
    c.set_ptp_interface(None, "docker0", bridge);
    c.ptp_liveness.default_card_lookup = Some(|| CARD.get());
    CARD.set(Some(bridge));
    (c, bridge)
}

/// dsync#260: the address of an unpinned node's card comes while another card was joined: taken
/// within seconds, not at the 30..300 s of the re-join schedule.
#[test]
fn an_unpinned_node_takes_its_card_when_the_address_comes_late_260() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _) = joined_before_its_card(count.clone(), 0);
    let t0 = Instant::now();
    let n = || count.load(Ordering::SeqCst);
    c.maybe_take_late_card(t0);
    c.maybe_take_late_card(t0 + ms(40_000));
    assert_eq!(n(), 0, "the same choice: nothing to do");
    CARD.set(Some(eth0().ip));
    c.maybe_take_late_card(t0 + ms(44_999));
    assert_eq!(n(), 0, "a look every 5 s");
    c.maybe_take_late_card(t0 + ms(45_000));
    assert_eq!(n(), 1, "the card is taken");
    assert_eq!(c.ptp_liveness.joined_ip, Some(eth0().ip));
    c.maybe_take_late_card(t0 + ms(50_000));
    assert_eq!(n(), 1, "once");
}

/// dsync#260: a card that lost its address is no choice, and a node that heard PTP once or is
/// pinned keeps its own rules (#112, #131).
#[test]
fn a_late_card_is_looked_for_only_before_the_first_ptp_and_unpinned_260() {
    let count = Arc::new(AtomicU32::new(0));
    let t0 = Instant::now();
    let (mut c, _) = joined_before_its_card(count.clone(), 0);
    c.maybe_take_late_card(t0);
    CARD.set(None);
    c.maybe_take_late_card(t0 + ms(5_000));
    let (mut heard, _) = joined_before_its_card(count.clone(), 0);
    heard.maybe_take_late_card(t0);
    heard.note_allowed_ptp_packet(t0);
    let (mut pinned, bridge) = joined_before_its_card(count.clone(), 0);
    pinned.maybe_take_late_card(t0);
    pinned.set_ptp_interface(Some("docker0".into()), "docker0", bridge);
    CARD.set(Some(eth0().ip));
    heard.maybe_take_late_card(t0 + ms(5_000));
    pinned.maybe_take_late_card(t0 + ms(5_000));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// dsync#260: an address that cannot be joined yet (still settling) is tried again at the next
/// look, and the failure is in `/status` at once.
#[test]
fn a_late_card_that_does_not_open_is_tried_again_at_the_next_look_260() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, _) = joined_before_its_card(count.clone(), 1);
    let t0 = Instant::now();
    c.maybe_take_late_card(t0);
    CARD.set(Some(eth0().ip));
    c.maybe_take_late_card(t0 + ms(5_000));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let published = c.status_shared.read().unwrap().rejoin.last_error.clone();
    assert!(published.is_some_and(|e| e.contains("cannot assign")));
    c.maybe_take_late_card(t0 + ms(10_000));
    assert_eq!(count.load(Ordering::SeqCst), 2, "tried again");
    assert_eq!(c.ptp_liveness.joined_ip, Some(eth0().ip));
}

/// dsync#260: the loop itself looks, and a card taken when PTP is stale is not opened a second
/// time by the #112 schedule in the same iteration (this network refuses its plain `rejoin`).
#[test]
fn the_loop_takes_a_late_card_260() {
    let count = Arc::new(AtomicU32::new(0));
    let (mut c, bridge) = joined_before_its_card(count.clone(), 0);
    c.ptp_liveness.late_card_look = Some((Instant::now() - ms(6_000), Some(bridge)));
    c.last_ptp_packet = Instant::now() - Duration::from_secs(PTP_TIMEOUT_SECS + 5);
    CARD.set(Some(eth0().ip));
    c.process_loop_iteration().expect("an iteration");
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
