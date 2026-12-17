//! dsync#237 — the controller marks the clock synchronized only while it is good, on the minute,
//! and only once `main` enabled it.

use super::*;
use crate::clock::MockSystemClock;
use crate::traits::{MockNtpSource, MockPtpNetwork};
use std::sync::atomic::{AtomicU32, Ordering};

type Ctl = PtpController<MockSystemClock, MockPtpNetwork, MockNtpSource>;

/// A legacy-discipline controller (the reported lock is the rate servo's, settable by hand) whose
/// clock counts its marks; every other clock call panics the mock.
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
    let mut c = PtpController::new(
        clock,
        MockPtpNetwork::new(),
        MockNtpSource::new(),
        Arc::new(RwLock::new(SyncStatus::default())),
        SystemConfig::default(),
    );
    c.date_sync.enabled = false;
    c
}

fn s(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

#[test]
fn a_locked_clock_is_marked_at_once_and_every_minute_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    c.enable_rtc_keeping();
    let t0 = Instant::now();
    c.last_ptp_packet = t0;
    c.rate.is_locked = true;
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
    c.enable_rtc_keeping();
    let t0 = Instant::now();
    c.last_ptp_packet = t0;
    c.rate.is_locked = false;
    c.maybe_keep_rtc(t0);
    assert_eq!(marks.load(Ordering::SeqCst), 0, "no [41], no mark");
    c.rate.is_locked = true;
    let stale = t0 + s(PTP_TIMEOUT_SECS + 5);
    c.maybe_keep_rtc(stale);
    assert_eq!(
        marks.load(Ordering::SeqCst),
        0,
        "locked but PTP stale: no mark"
    );
}

#[test]
fn a_controller_main_did_not_enable_never_marks_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), false);
    let t0 = Instant::now();
    c.last_ptp_packet = t0;
    c.rate.is_locked = true;
    c.maybe_keep_rtc(t0);
    c.maybe_keep_rtc(t0 + s(120));
    assert_eq!(marks.load(Ordering::SeqCst), 0);
}

#[test]
fn a_failing_mark_is_retried_every_ten_seconds_237() {
    let marks = Arc::new(AtomicU32::new(0));
    let mut c = controller(marks.clone(), true);
    c.enable_rtc_keeping();
    let t0 = Instant::now();
    c.rate.is_locked = true;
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
