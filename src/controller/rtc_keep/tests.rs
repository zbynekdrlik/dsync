//! dsync#237 — the controller marks the clock synchronized only while it is good (the reported
//! [41] lock, PTP live, a confirmed date), on the minute, only once `main` enabled it, and never
//! while another time service runs.

use super::*;
use crate::clock::MockSystemClock;
use crate::traits::{MockNtpSource, MockPtpNetwork};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

type Ctl = PtpController<MockSystemClock, MockPtpNetwork, MockNtpSource>;

/// A controller whose clock counts its marks (every other clock call panics the mock).
fn controller(marks: Arc<AtomicU32>, fail: bool) -> Ctl {
    let mut clock = MockSystemClock::new();
    clock.expect_mark_synchronized().returning(move || {
        marks.fetch_add(1, Ordering::SeqCst);
        if fail {
            Err(anyhow::anyhow!("EPERM"))
        } else {
            Ok(())
        }
    });
    PtpController::new(
        clock,
        MockPtpNetwork::new(),
        MockNtpSource::new(),
        Arc::new(RwLock::new(SyncStatus::default())),
        SystemConfig::default(),
    )
}

fn no_other_service() -> RtcProbe {
    Box::new(|| None)
}

/// The legacy discipline (the reported lock is the rate servo's, settable by hand), locked, PTP
/// live at `now` and the date measured against NTP.
fn good_legacy(c: &mut Ctl, now: Instant) {
    c.date_sync.enabled = false;
    c.rate.is_locked = true;
    c.last_ptp_packet = now;
    c.last_ntp_offset_us = Some(120);
}

fn s(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

#[test]
fn a_locked_clock_is_marked_at_once_and_every_minute_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    c.enable_rtc_keeping(no_other_service());
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 1);
    for sec in 1..60 {
        c.last_ptp_packet = t0 + s(sec);
        c.maybe_keep_rtc(t0 + s(sec));
    }
    assert_eq!(
        marks.load(Ordering::SeqCst),
        1,
        "not again within the minute"
    );
    c.last_ptp_packet = t0 + s(60);
    c.maybe_keep_rtc(t0 + s(60));
    assert_eq!(marks.load(Ordering::SeqCst), 2);
}

#[test]
fn an_unlocked_or_stale_clock_is_never_marked_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    c.enable_rtc_keeping(no_other_service());
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    c.rate.is_locked = false;
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 0, "no [41], no mark");
    c.rate.is_locked = true;
    c.maybe_keep_rtc(t0 + s(PTP_TIMEOUT_SECS + 5));
    assert_eq!(
        marks.load(Ordering::SeqCst),
        0,
        "locked but PTP stale: no mark"
    );
}

#[test]
fn a_locked_clock_on_an_unconfirmed_date_is_never_marked_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    c.enable_rtc_keeping(no_other_service());
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    // No NTP reading yet (the boot reading failed): the wall is the RTC's own date.
    c.last_ntp_offset_us = None;
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 0, "no reading, no mark");
    // The boot reading found the wall 79 s off (the step follows it): still not confirmed.
    c.last_ntp_offset_us = Some(79_163_511);
    c.maybe_keep_rtc(t0 + s(1));
    assert_eq!(
        marks.load(Ordering::SeqCst),
        0,
        "a reading 79 s off confirms nothing"
    );
    // The next reading finds the wall corrected: marked.
    c.last_ntp_offset_us = Some(-850);
    c.maybe_keep_rtc(t0 + s(2));
    assert_eq!(marks.load(Ordering::SeqCst), 1);
}

#[test]
fn a_stale_ntp_reading_stops_the_marks_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    c.enable_rtc_keeping(no_other_service());
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    c.last_ntp_success = Some(Instant::now());
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 1, "a fresh reading: marked");
    // The upstream died an hour ago: the last reading no longer vouches for the date.
    c.last_ntp_success = Some(Instant::now() - Duration::from_secs(3600));
    assert!(c.ntp_measurement_is_stale());
    c.last_ptp_packet = t0 + s(60);
    c.maybe_keep_rtc(t0 + s(60));
    assert_eq!(marks.load(Ordering::SeqCst), 1, "stale: no renewal");
}

#[test]
fn an_ntp_success_records_the_reading_that_confirms_the_date_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks, false);
    assert_eq!(c.last_ntp_offset_us, None);
    let m = crate::ntp::NtpMeasurement {
        offset: Duration::ZERO,
        sign: 1,
        spread_us: 0,
        sample_count: 5,
        pcap_active: false,
    };
    c.record_ntp_success(79_163_511, &m);
    assert_eq!(c.last_ntp_offset_us, Some(79_163_511));
    c.record_ntp_success(-850, &m);
    assert_eq!(c.last_ntp_offset_us, Some(-850));
}

#[test]
fn the_phase_lock_gate_decides_under_the_default_discipline_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    c.enable_rtc_keeping(no_other_service());
    assert!(
        c.date_sync.enabled,
        "the default discipline is the phase lock"
    );
    let t0 = Instant::now();
    c.last_ptp_packet = t0;
    c.last_ntp_offset_us = Some(0);
    c.rate.is_locked = true; // the rate servo's lock alone is not [41]
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 0, "[41] not set: no mark");
    while !c.date_sync.lock_gate.locked() {
        c.date_sync.lock_gate.on_window(true, Some(0));
    }
    c.maybe_keep_rtc(t0 + s(1));
    assert_eq!(marks.load(Ordering::SeqCst), 1, "[41] set: marked");
    c.date_sync.lock_gate.reset();
    c.last_ptp_packet = t0 + s(120); // PTP live: only the gate says no
    c.maybe_keep_rtc(t0 + s(120));
    assert_eq!(marks.load(Ordering::SeqCst), 1, "[41] cleared: no renewal");
}

#[test]
fn a_controller_main_did_not_enable_never_marks_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    c.maybe_keep_rtc(t0);
    c.maybe_keep_rtc(t0 + s(120));
    assert_eq!(marks.load(Ordering::SeqCst), 0);
}

#[test]
fn another_time_service_stops_the_marks_while_it_runs_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    let running = Arc::new(Mutex::new(None::<String>));
    let seen = running.clone();
    c.enable_rtc_keeping(Box::new(move || seen.lock().unwrap().clone()));
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 1);
    *running.lock().unwrap() = Some("chronyd".into());
    for sec in [60, 120, 180] {
        c.last_ptp_packet = t0 + s(sec);
        c.maybe_keep_rtc(t0 + s(sec));
    }
    assert_eq!(marks.load(Ordering::SeqCst), 1, "never while chronyd runs");
    *running.lock().unwrap() = None;
    c.last_ptp_packet = t0 + s(240);
    c.maybe_keep_rtc(t0 + s(240));
    assert_eq!(
        marks.load(Ordering::SeqCst),
        2,
        "dsync keeps it again once chronyd is gone"
    );
}

#[test]
fn a_failing_mark_is_retried_every_ten_seconds_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), true);
    c.enable_rtc_keeping(no_other_service());
    let t0 = Instant::now();
    good_legacy(&mut c, t0);
    for sec in 0..=30 {
        c.last_ptp_packet = t0 + s(sec);
        c.maybe_keep_rtc(t0 + s(sec));
    }
    assert_eq!(marks.load(Ordering::SeqCst), 4, "at 0, 10, 20 and 30 s");
}

#[test]
fn the_loop_iteration_runs_the_rtc_keeping_237() {
    let src = include_str!("../../controller.rs");
    let iteration = &src[src.find("pub fn process_loop_iteration").unwrap()..];
    let body = &iteration[..iteration
        .find("let received = self.network.recv_packet()")
        .unwrap()];
    assert!(
        body.contains("self.maybe_keep_rtc("),
        "wired before the receive"
    );
}
