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
    assert_eq!(k.probed(t0, None), KeeperChange::Same);
    assert!(!k.left_to_another());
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
    assert!(!k.due(t0, false), "no good clock, no mark");
    assert!(k.due(t0 + s(1), true));
    k.marked(t0 + s(1));
    assert!(!k.due(t0 + s(10), false));
    // Good again 5 s later: marked at once, not a minute after the last mark, and logged.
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
fn another_keeper_found_later_stops_the_marks_and_its_end_resumes_them_237() {
    let t0 = Instant::now();
    let mut k = RtcKeep::default();
    k.enable();
    assert!(k.due(t0, true));
    assert_eq!(k.probed(t0, None), KeeperChange::Same);
    k.marked(t0);
    // chronyd starts: found at the next due moment, nothing marked.
    assert!(k.due(t0 + s(60), true));
    assert_eq!(
        k.probed(t0 + s(60), Some("chronyd".into())),
        KeeperChange::LeftTo("chronyd".into())
    );
    assert!(k.left_to_another());
    assert!(
        !k.due(t0 + s(100), true),
        "probed again only a minute later"
    );
    assert!(k.due(t0 + s(120), true));
    assert_eq!(
        k.probed(t0 + s(120), Some("chronyd".into())),
        KeeperChange::Same
    );
    assert_eq!(
        k.probed(t0 + s(180), Some("ntpd".into())),
        KeeperChange::LeftTo("ntpd".into()),
        "another service: logged again"
    );
    // It is gone: dsync keeps the clock again and logs the first mark.
    assert!(k.due(t0 + s(240), true));
    assert_eq!(k.probed(t0 + s(240), None), KeeperChange::Back);
    assert!(!k.left_to_another());
    assert!(k.marked(t0 + s(240)));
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
fn any_running_time_service_keeps_the_clock_237() {
    assert_eq!(foreign_keeper(&["systemd", "dsync", "sshd"]), None);
    assert_eq!(
        foreign_keeper(&["systemd", "systemd-timesyn"]).as_deref(),
        Some("systemd-timesyn")
    );
    assert_eq!(foreign_keeper(&["ntpd\n"]).as_deref(), Some("ntpd"));
    assert_eq!(foreign_keeper(&["chronyd"]).as_deref(), Some("chronyd"));
    assert_eq!(
        foreign_keeper(&["chronyc", "ntpdate"]),
        None,
        "a client is not a keeper"
    );
}

#[test]
fn the_keeper_names_itself_237() {
    assert_eq!(Keeper::Dsync.name(), "dsync");
    assert_eq!(Keeper::Foreign("chronyd".into()).name(), "chronyd");
}

#[test]
fn a_mark_clears_only_the_unsync_bit_and_never_sets_the_frequency_237() {
    let pll_nano_unsync = 0x0001 | 0x2000 | STA_UNSYNC;
    let r = mark_request(pll_nano_unsync);
    assert_eq!(r.status, 0x0001 | 0x2000);
    assert_eq!(r.modes, ADJ_STATUS | ADJ_MAXERROR | ADJ_ESTERROR);
    assert_eq!(r.modes & ADJ_FREQUENCY, 0);
    assert_eq!(
        (r.maxerror, r.esterror),
        (MARK_MAXERROR_US, MARK_ESTERROR_US)
    );
    assert!(
        r.maxerror < 16_000_000,
        "under the kernel's NTP_PHASE_LIMIT"
    );
    assert_eq!(
        mark_request(0x2000).status,
        0x2000,
        "already synchronized: unchanged"
    );
}

#[test]
fn an_unmark_sets_only_the_unsync_bit_237() {
    let r = unmark_request(0x0001 | 0x2000);
    assert_eq!(r.status, 0x0001 | 0x2000 | STA_UNSYNC);
    assert_eq!(r.modes, ADJ_STATUS);
}

#[cfg(target_os = "linux")]
#[test]
fn the_spelled_out_bits_are_the_kernels_237() {
    assert_eq!(ADJ_FREQUENCY, libc::ADJ_FREQUENCY as u32);
    assert_eq!(ADJ_MAXERROR, libc::ADJ_MAXERROR as u32);
    assert_eq!(ADJ_ESTERROR, libc::ADJ_ESTERROR as u32);
    assert_eq!(ADJ_STATUS, libc::ADJ_STATUS as u32);
    assert_eq!(STA_UNSYNC, libc::STA_UNSYNC);
}

#[test]
fn only_a_reading_within_five_seconds_confirms_the_date_237() {
    assert!(!date_confirmed(None));
    assert!(date_confirmed(Some(0)));
    assert!(
        date_confirmed(Some(-1_500_000)),
        "a day's drift before the nightly step"
    );
    assert!(date_confirmed(Some(DATE_CONFIRM_BOUND_US)));
    assert!(!date_confirmed(Some(DATE_CONFIRM_BOUND_US + 1)));
    assert!(
        !date_confirmed(Some(-79_163_511)),
        "a boot on a 79 s-off RTC"
    );
    assert!(!date_confirmed(Some(i64::MIN)));
}

#[test]
fn ptpd_keeps_the_clock_too_237() {
    assert_eq!(foreign_keeper(&["ptpd2"]).as_deref(), Some("ptpd2"));
    assert_eq!(foreign_keeper(&["ptpd"]).as_deref(), Some("ptpd"));
}
