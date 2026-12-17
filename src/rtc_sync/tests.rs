use super::*;

fn s(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

#[test]
fn a_disabled_keeper_never_marks_237() {
    let t0 = Instant::now();
    let mut k = RtcKeep::default();
    assert!(!k.enabled());
    assert!(!k.due(t0, true));
    assert!(!k.due(t0 + s(3600), true));
}

#[test]
fn a_good_clock_is_marked_at_once_then_every_minute_237() {
    let t0 = Instant::now();
    let mut k = RtcKeep::default();
    k.enable();
    assert!(k.due(t0, true));
    assert!(k.marked(t0), "the first mark is the one to log");
    assert!(!k.due(t0 + s(59), true));
    assert!(k.due(t0 + REASSERT_EVERY, true));
    assert!(
        !k.marked(t0 + REASSERT_EVERY),
        "a renewal is not logged at info"
    );
    assert!(!k.due(t0 + s(100), true));
}

#[test]
fn a_bad_clock_is_never_marked_and_its_return_marks_at_once_237() {
    let t0 = Instant::now();
    let mut k = RtcKeep::default();
    k.enable();
    assert!(!k.due(t0, false), "no lock, no mark");
    assert!(k.due(t0 + s(1), true));
    k.marked(t0 + s(1));
    assert!(!k.due(t0 + s(10), false));
    // The lock is back 5 s later: marked at once, not a minute after the last mark, and logged.
    assert!(k.due(t0 + s(15), true));
    assert!(k.marked(t0 + s(15)));
}

#[test]
fn a_failed_mark_warns_once_and_is_tried_again_after_ten_seconds_237() {
    let t0 = Instant::now();
    let mut k = RtcKeep::default();
    k.enable();
    assert!(k.due(t0, true));
    assert!(k.failed(t0), "the first failure warns");
    assert!(!k.due(t0 + s(9), true));
    assert!(k.due(t0 + RETRY_AFTER, true));
    assert!(!k.failed(t0 + RETRY_AFTER), "a repeat is not a new warning");
    assert!(k.due(t0 + s(20), true));
    assert!(
        k.marked(t0 + s(20)),
        "the first success after the streak is logged"
    );
    assert!(!k.due(t0 + s(30), true), "back on the minute schedule");
    assert!(k.due(t0 + s(80), true));
}

#[test]
fn the_offset_is_the_rtc_minus_the_system_clock_in_whole_seconds_237() {
    let wall = 1_797_494_829_400_000_000_i64; // .4 s into a second
    assert_eq!(rtc_offset_s(1_797_494_829, wall), 0);
    assert_eq!(rtc_offset_s(1_797_494_818, wall), -11);
    assert_eq!(rtc_offset_s(1_797_494_908, wall), 79);
    assert_eq!(rtc_offset_s(-1, -1), 0, "floored before the epoch too");
}

#[test]
fn another_time_service_keeps_the_rtc_237() {
    let none: Option<&str> = None;
    assert_eq!(foreign_keeper(&["systemd", "dsync", "sshd"], none), None);
    assert_eq!(
        foreign_keeper(&["systemd", "systemd-timesyn"], none).as_deref(),
        Some("systemd-timesyn")
    );
    assert_eq!(foreign_keeper(&["ntpd\n"], none).as_deref(), Some("ntpd"));
    assert_eq!(foreign_keeper(&["ntpsec"], none).as_deref(), Some("ntpsec"));
}

#[test]
fn chrony_keeps_the_rtc_only_with_an_active_rtcsync_237() {
    let with = "server a iburst\nrtcsync\nmakestep 1 3\n";
    let commented = "server a iburst\n# rtcsync\n! rtcsync\n";
    let prefix = "rtcsyncx\n  rtcsync   \n";
    assert_eq!(
        foreign_keeper(&["chronyd"], Some(with)).as_deref(),
        Some("chronyd")
    );
    assert_eq!(foreign_keeper(&["chronyd"], Some(commented)), None);
    assert_eq!(foreign_keeper(&["chronyd"], None), None, "no config read");
    assert_eq!(
        foreign_keeper(&["chronyd"], Some(prefix)).as_deref(),
        Some("chronyd"),
        "indented directive counts, a longer word does not"
    );
    assert_eq!(
        foreign_keeper(&["sshd"], Some(with)),
        None,
        "the config alone is not a keeper"
    );
}

#[test]
fn the_keeper_names_itself_237() {
    assert_eq!(Keeper::Dsync.name(), "dsync");
    assert_eq!(Keeper::Foreign("chronyd".into()).name(), "chronyd");
}

#[test]
fn a_mark_clears_only_the_unsync_bit_237() {
    assert_eq!(STA_UNSYNC, libc_sta_unsync());
    let pll_nano_unsync = 0x0001 | 0x2000 | STA_UNSYNC;
    assert_eq!(synchronized_status(pll_nano_unsync), 0x0001 | 0x2000);
    assert_eq!(synchronized_status(STA_UNSYNC), 0);
    assert_eq!(
        synchronized_status(0x2000),
        0x2000,
        "already synchronized: unchanged"
    );
}

#[cfg(target_os = "linux")]
fn libc_sta_unsync() -> i32 {
    libc::STA_UNSYNC
}

#[cfg(not(target_os = "linux"))]
fn libc_sta_unsync() -> i32 {
    STA_UNSYNC
}
