use super::*;
use std::net::TcpListener;
use std::thread;

/// A real answer of `GET /status HTTP/1.0` from a locked dev1 daemon (dsync 1.17.0,
/// captured 14.10.2026 for issue 132).
const REAL_RESPONSE: &[u8] = include_bytes!("../../tests/fixtures/tray/status_response_200.http");

fn status(mode: &str, locked: bool, settled: bool, rate: f64) -> TrayStatus {
    TrayStatus {
        mode: mode.to_string(),
        is_locked: locked,
        settled,
        smoothed_rate_ppm: rate,
        clock_alarm_interval_s: 60,
        ..TrayStatus::default()
    }
}

fn pixel(rgba: &[u8], x: usize, y: usize) -> [u8; 4] {
    let i = (y * ICON_SIZE as usize + x) * 4;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

// ---------------------------------------------------------------------------
// state + colour
// ---------------------------------------------------------------------------

#[test]
fn each_state_has_its_windows_colour() {
    let cases = [
        (
            status("NTP-only", false, true, 3.0),
            TrayState::NtpOnly,
            RGB_NTP_ONLY,
        ),
        (status("NANO", true, true, 0.0), TrayState::Nano, RGB_NANO),
        (
            status("LOCK", true, true, 0.0),
            TrayState::Locked,
            RGB_LOCKED,
        ),
        (
            status("PROD", false, true, 0.0),
            TrayState::Settled,
            RGB_ACQUIRING,
        ),
        (
            status("ACQ", false, false, 0.0),
            TrayState::Acquiring,
            RGB_ACQUIRING,
        ),
    ];
    for (s, state, rgb) in cases {
        assert_eq!(tray_state(Some(&s)), state, "{:?}", s.mode);
        assert_eq!(icon_spec(Some(&s), false).rgb, rgb, "{:?}", s.mode);
    }
    assert_eq!(tray_state(None), TrayState::Offline);
    assert_eq!(icon_spec(None, false).rgb, RGB_OFFLINE);
}

#[test]
fn offline_is_never_green_and_has_no_ring() {
    for badge in [false, true] {
        let spec = icon_spec(None, badge);
        assert_eq!(spec.rgb, [220, 53, 69]);
        assert_ne!(spec.rgb, RGB_LOCKED);
        assert_ne!(spec.rgb, RGB_NANO);
        assert_eq!(spec.pulse, 0.0);
        assert_eq!(spec.update_badge, badge);
    }
}

#[test]
fn ntp_only_and_nano_win_over_the_lock_flag() {
    // The mode decides first, exactly like the Windows tray always did.
    assert_eq!(
        tray_state(Some(&status("NTP-only", true, true, 0.0))),
        TrayState::NtpOnly
    );
    assert_eq!(
        tray_state(Some(&status("NANO", false, false, 0.0))),
        TrayState::Nano
    );
    // An empty mode (old daemon) falls back to the lock / settled flags.
    assert_eq!(
        tray_state(Some(&status("", true, false, 0.0))),
        TrayState::Locked
    );
    assert_eq!(
        tray_state(Some(&status("", false, true, 0.0))),
        TrayState::Settled
    );
}

#[test]
fn pulse_follows_the_drift_rate_per_state() {
    // Locked: |rate| / 20, capped at 1.
    assert_eq!(
        icon_spec(Some(&status("LOCK", true, true, -5.0)), false).pulse,
        0.25
    );
    assert_eq!(
        icon_spec(Some(&status("LOCK", true, true, 80.0)), false).pulse,
        1.0
    );
    // NANO: |rate| / 5.
    assert_eq!(
        icon_spec(Some(&status("NANO", true, true, 2.5)), false).pulse,
        0.5
    );
    assert_eq!(
        icon_spec(Some(&status("NANO", true, true, -9.0)), false).pulse,
        1.0
    );
    // Settled, not locked: at least 0.3.
    assert_eq!(
        icon_spec(Some(&status("PROD", false, true, 0.0)), false).pulse,
        0.3
    );
    assert_eq!(
        icon_spec(Some(&status("PROD", false, true, 10.0)), false).pulse,
        0.5
    );
    // NTP-only and acquiring: no ring.
    assert_eq!(
        icon_spec(Some(&status("NTP-only", false, true, 10.0)), false).pulse,
        0.0
    );
    assert_eq!(
        icon_spec(Some(&status("ACQ", false, false, 10.0)), false).pulse,
        0.0
    );
}

/// The rings of a clock in `mode` whose drift reads `rates`, one reading every 2 s from a new icon.
fn rings(mode: &str, rates: &[f64]) -> Vec<f32> {
    let (mut steady, start) = (SteadyIcon::default(), Instant::now());
    let ring = |(i, rate): (usize, &f64)| {
        let now = start + Duration::from_secs(2 * i as u64);
        let status = status(mode, true, true, *rate);
        steady.next(Some(&status), false, now).pulse
    };
    rates.iter().enumerate().map(ring).collect()
}

/// dsync#256: like the smoothed drift of strih-snv, 0 to 3 us/s, and a spike far above it.
fn wavering(i: usize) -> f64 {
    match i % 14 {
        13 => 18.0,
        i => i as f64 * 0.23,
    }
}

#[test]
fn a_wavering_drift_keeps_the_ring() {
    let rates: Vec<f64> = (0..20_000).map(wavering).collect();
    for mode in ["LOCK", "NANO"] {
        let rings = rings(mode, &rates);
        assert!(rings.iter().all(|ring| *ring == 0.0), "{mode}: {rings:?}");
    }
}

#[test]
fn a_spike_at_the_first_reading_does_not_stay() {
    let rates: Vec<f64> = (13..2_000).map(wavering).collect();
    let rings = rings("LOCK", &rates);
    assert_eq!(rings[0], 0.9);
    let after = rings[16];
    assert!(after < 0.15, "{rings:?}");
    assert!(rings[16..].iter().all(|ring| *ring == after), "{rings:?}");
}

#[test]
fn a_drift_that_moved_and_stayed_gets_its_ring_after_the_wait() {
    // For 60 s none, then 8 to 12 us/s: a ring of 0.4 to 0.6.
    let mut rates = vec![0.0; 30];
    rates.extend([10.0, 12.0, 8.0].iter().cycle().take(60));
    let rings = rings("LOCK", &rates);
    // 12 of the last 16 readings are clear with the 12th.
    assert!(rings[..41].iter().all(|ring| *ring == 0.0), "{rings:?}");
    assert!(rings[41..].iter().all(|ring| *ring == 0.5), "{rings:?}");
}

#[test]
fn a_drift_that_falls_takes_the_ring_away_in_one_step() {
    // As after a lock: strong for 60 s, then soon still.
    let mut rates = vec![20.0; 30];
    rates.extend([15.0, 8.0, 3.0]);
    rates.extend([0.0; 60]);
    let rings = rings("LOCK", &rates);
    assert!(rings[..41].iter().all(|ring| *ring == 1.0), "{rings:?}");
    assert!(rings[41..].iter().all(|ring| *ring == 0.0), "{rings:?}");
}

#[test]
fn a_drift_that_comes_back_keeps_the_ring() {
    let mut rates = vec![0.0; 16];
    rates.extend([10.0; 11]);
    rates.extend([0.0; 16]);
    let rings = rings("LOCK", &rates);
    assert!(rings.iter().all(|ring| *ring == 0.0), "{rings:?}");
}

#[test]
fn a_drift_that_jumps_from_side_to_side_is_not_one_that_stayed() {
    let mut rates = vec![10.0];
    rates.extend([0.0, 20.0].iter().cycle().take(60));
    let rings = rings("LOCK", &rates);
    assert!(rings.iter().all(|ring| *ring == 0.5), "{rings:?}");
}

#[test]
fn another_state_or_badge_shows_at_once() {
    let (mut steady, now) = (SteadyIcon::default(), Instant::now());
    let locked = status("LOCK", true, true, 2.0);
    let first = steady.next(Some(&locked), false, now);
    assert_eq!(first, icon_spec(Some(&locked), false));
    // The badge alone, on and off.
    assert!(steady.next(Some(&locked), true, now).update_badge);
    assert!(!steady.next(Some(&locked), false, now).update_badge);
    assert_eq!(steady.next(None, false, now), icon_spec(None, false));
    assert_eq!(steady.next(Some(&locked), false, now), first);
    // Settled and acquiring have one colour and differ in the ring alone.
    let settled = status("PROD", false, true, 0.0);
    let acquiring = status("ACQ", false, false, 0.0);
    assert_eq!(steady.next(Some(&settled), false, now).pulse, 0.3);
    assert_eq!(steady.next(Some(&acquiring), false, now).pulse, 0.0);
}

#[test]
fn what_was_read_before_another_state_does_not_count_for_its_ring() {
    let (mut steady, start) = (SteadyIcon::default(), Instant::now());
    let mut at = |second, mode, rate| {
        let now = start + Duration::from_secs(second);
        steady
            .next(Some(&status(mode, true, true, rate)), false, now)
            .pulse
    };
    assert_eq!(at(0, "LOCK", 0.0), 0.0);
    for second in 1..29 {
        assert_eq!(at(second, "LOCK", 20.0), 0.0);
    }
    assert_eq!(at(29, "FALLBACK", 0.0), 0.0);
    for second in 30..60 {
        assert_eq!(at(second, "FALLBACK", 20.0), 0.0, "{second}");
    }
    assert_eq!(at(60, "FALLBACK", 20.0), 1.0);
}

#[test]
fn update_badge_is_passed_through() {
    assert!(icon_spec(Some(&status("LOCK", true, true, 0.0)), true).update_badge);
    assert!(!icon_spec(Some(&status("LOCK", true, true, 0.0)), false).update_badge);
}

#[test]
fn state_labels_are_distinct() {
    let all = [
        TrayState::Offline,
        TrayState::NtpOnly,
        TrayState::Nano,
        TrayState::Locked,
        TrayState::Fallback,
        TrayState::Settled,
        TrayState::Acquiring,
    ];
    let labels: std::collections::HashSet<_> = all.iter().map(|s| s.label()).collect();
    assert_eq!(labels.len(), all.len());
    assert_eq!(TrayState::Locked.label(), "LOCK");
    assert_eq!(TrayState::Offline.label(), "OFFLINE");
}

// ---------------------------------------------------------------------------
// pixels
// ---------------------------------------------------------------------------

#[test]
fn rendered_icon_is_32x32_rgba() {
    let rgba = render_icon_rgba(&IconSpec::plain(RGB_LOCKED));
    assert_eq!(rgba.len(), 32 * 32 * 4);
}

#[test]
fn rendered_icon_fill_corner_and_edge() {
    let rgba = render_icon_rgba(&IconSpec::plain(RGB_OFFLINE));
    // The face off the clock hands is the solid fill (dsync#177: the centre is the hands' hub).
    assert_eq!(pixel(&rgba, 10, 21), [220, 53, 69, 255]);
    // The corners are transparent.
    assert_eq!(pixel(&rgba, 0, 0), [0, 0, 0, 0]);
    assert_eq!(pixel(&rgba, 31, 31), [0, 0, 0, 0]);
    // Without a ring, the ring band is transparent too (x = 29: dist 13.5 from centre).
    assert_eq!(pixel(&rgba, 29, 15), [0, 0, 0, 0]);
    // The fill edge is anti-aliased: alpha strictly between 0 and 255 somewhere on row 15.
    let edge = (0..32)
        .map(|x| pixel(&rgba, x, 15)[3])
        .any(|a| a > 0 && a < 255);
    assert!(edge);
}

#[test]
fn rendered_ring_is_a_brighter_fading_tint() {
    let rgba = render_icon_rgba(&IconSpec {
        rgb: RGB_LOCKED,
        pulse: 1.0,
        update_badge: false,
    });
    // dist(x=27.5, y=15.5 → centre 16) = 11.5 → ring_pos 0.125 → alpha 157.
    let inner = pixel(&rgba, 27, 15);
    assert_eq!(&inner[..3], &[52, 217, 89]);
    assert_eq!(inner[3], 157);
    // Further out fades: dist 13.5 → ring_pos 0.625 → alpha 67.
    let outer = pixel(&rgba, 29, 15);
    assert_eq!(outer[3], 67);
    assert!(outer[3] < inner[3]);
    // A bright channel is clamped at 255.
    let yellow = render_icon_rgba(&IconSpec {
        rgb: RGB_ACQUIRING,
        pulse: 1.0,
        update_badge: false,
    });
    assert_eq!(&pixel(&yellow, 27, 15)[..3], &[255, 250, 9]);
}

#[test]
fn rendered_badge_is_orange_and_covers_the_fill() {
    let spec = IconSpec {
        rgb: RGB_LOCKED,
        pulse: 0.0,
        update_badge: true,
    };
    let rgba = render_icon_rgba(&spec);
    assert_eq!(pixel(&rgba, 24, 6), [255, 152, 0, 255]);
    // (21, 10) is inside both the badge and the fill: the badge wins.
    assert_eq!(&pixel(&rgba, 21, 10)[..3], &[255, 152, 0]);
    let plain = render_icon_rgba(&IconSpec::plain(RGB_LOCKED));
    assert_eq!(&pixel(&plain, 21, 10)[..3], &RGB_LOCKED);
    assert_eq!(pixel(&plain, 24, 6), [0, 0, 0, 0]);
}

// ---------------------------------------------------------------------------
// texts
// ---------------------------------------------------------------------------

#[test]
fn status_texts_match_the_windows_format() {
    let s = TrayStatus {
        mode: "LOCK".into(),
        is_locked: true,
        smoothed_rate_ppm: -1.94,
        drift_ppm: 41.99,
        ntp_offset_us: 17,
        accumulated_phase_us: 2527.4,
        gm_source_ip: Some("10.77.9.230".parse().unwrap()),
        ..TrayStatus::default()
    };
    let t = status_texts(&s, "1.18.0");
    assert_eq!(
        t.tooltip,
        "dsync v1.18.0\nMode: LOCK | Drift: -1.9us/s\nFreq Adj: +42.0ppm\n\
         NTP Offset: +17us\nAccum. Phase: +2527us\nPTP Master: 10.77.9.230"
    );
    assert_eq!(t.status_line, "LOCK | Drift: -1.9us/s");
    assert_eq!(t.mode_line, "Mode: LOCK | Adj: +42.0ppm");
    assert_eq!(t.gm_line, "PTP Master: 10.77.9.230");
}

#[test]
fn small_phase_and_missing_master_are_left_out() {
    let s = TrayStatus {
        mode: "NANO".into(),
        accumulated_phase_us: -9.9,
        ntp_offset_us: -3,
        ..TrayStatus::default()
    };
    let t = status_texts(&s, "1.0.0");
    assert_eq!(
        t.tooltip,
        "dsync v1.0.0\nMode: NANO | Drift: +0.0us/s\nFreq Adj: +0.0ppm\nNTP Offset: -3us"
    );
    assert_eq!(t.gm_line, "PTP Master: --");
}

#[test]
fn mode_name_falls_back_for_an_old_daemon() {
    assert_eq!(mode_name(&status("", true, true, 0.0)), "LOCK");
    assert_eq!(mode_name(&status("", false, true, 0.0)), "ACQ");
    assert_eq!(mode_name(&status("PROD", false, true, 0.0)), "PROD");
}

#[test]
fn connecting_texts_name_the_version() {
    let texts = connecting_texts("1.2.3");
    assert_eq!(texts.tooltip, "dsync v1.2.3 - Connecting...");
    assert_eq!(texts.status_line, "Status: Connecting...");
}

#[test]
fn offline_texts_are_the_windows_offline_texts() {
    let t = offline_texts("1.18.0");
    assert_eq!(t.tooltip, "dsync v1.18.0\nService Offline");
    assert_eq!(t.status_line, "Service Offline");
    assert_eq!(t.mode_line, "--");
    assert_eq!(t.gm_line, "PTP Master: --");
}

// ---------------------------------------------------------------------------
// clock alarm cadence
// ---------------------------------------------------------------------------

fn alarm(active: bool, since: Option<u64>) -> ClockAlarmStatus {
    ClockAlarmStatus {
        active,
        since,
        reason: if active {
            "PTP stale".to_string()
        } else {
            String::new()
        },
    }
}

#[test]
fn alarm_raises_once_per_interval() {
    let t0 = Instant::now();
    let mut c = ClockAlarmCadence::new();
    let a = alarm(true, Some(1_000));
    assert_eq!(
        c.decide(&a, 60, t0),
        AlarmAction::Raise(compose_message("PTP stale", Some(1_000)))
    );
    assert_eq!(
        c.decide(&a, 60, t0 + Duration::from_secs(1)),
        AlarmAction::Quiet
    );
    assert_eq!(
        c.decide(&a, 60, t0 + Duration::from_secs(59)),
        AlarmAction::Quiet
    );
    assert!(matches!(
        c.decide(&a, 60, t0 + Duration::from_secs(60)),
        AlarmAction::Raise(_)
    ));
    assert_eq!(
        c.decide(&a, 60, t0 + Duration::from_secs(61)),
        AlarmAction::Quiet
    );
}

#[test]
fn a_new_episode_raises_at_once() {
    let t0 = Instant::now();
    let mut c = ClockAlarmCadence::new();
    assert!(matches!(
        c.decide(&alarm(true, Some(1_000)), 60, t0),
        AlarmAction::Raise(_)
    ));
    assert!(matches!(
        c.decide(&alarm(true, Some(2_000)), 60, t0 + Duration::from_secs(2)),
        AlarmAction::Raise(_)
    ));
}

#[test]
fn the_interval_is_floored_at_ten_seconds() {
    let t0 = Instant::now();
    let mut c = ClockAlarmCadence::new();
    let a = alarm(true, Some(5));
    assert!(matches!(c.decide(&a, 0, t0), AlarmAction::Raise(_)));
    assert_eq!(
        c.decide(&a, 0, t0 + Duration::from_secs(9)),
        AlarmAction::Quiet
    );
    assert!(matches!(
        c.decide(&a, 0, t0 + Duration::from_secs(10)),
        AlarmAction::Raise(_)
    ));
}

#[test]
fn clearing_reports_once_then_stays_quiet() {
    let t0 = Instant::now();
    let mut c = ClockAlarmCadence::new();
    // Never active: quiet.
    assert_eq!(c.decide(&alarm(false, None), 60, t0), AlarmAction::Quiet);
    assert!(matches!(
        c.decide(&alarm(true, Some(7)), 60, t0),
        AlarmAction::Raise(_)
    ));
    assert_eq!(
        c.decide(&alarm(false, None), 60, t0 + Duration::from_secs(3)),
        AlarmAction::Cleared
    );
    assert_eq!(
        c.decide(&alarm(false, None), 60, t0 + Duration::from_secs(4)),
        AlarmAction::Quiet
    );
    // A later episode raises again at once.
    assert!(matches!(
        c.decide(&alarm(true, Some(9)), 60, t0 + Duration::from_secs(5)),
        AlarmAction::Raise(_)
    ));
}

// ---------------------------------------------------------------------------
// HTTP status
// ---------------------------------------------------------------------------

#[test]
fn the_real_daemon_answer_parses() {
    let s = parse_status_response(REAL_RESPONSE).expect("real answer parses");
    assert_eq!(s.mode, "LOCK");
    assert!(s.is_locked);
    assert!(s.settled);
    assert_eq!(s.gm_source_ip, Some("10.77.9.230".parse().unwrap()));
    assert_eq!(s._gm_uuid, Some([0, 29, 193, 8, 2, 20]));
    assert!(!s.clock_alarm.active);
    assert_eq!(tray_state(Some(&s)), TrayState::Locked);
}

#[test]
fn a_minimal_old_status_gets_the_defaults() {
    let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n\
        {\"offset_ns\":1,\"drift_ppm\":0.5,\"gm_uuid\":null,\"settled\":false,\"updated_ts\":9}";
    let s = parse_status_response(raw).expect("minimal status parses");
    assert_eq!(s.clock_alarm_interval_s, 60);
    assert_eq!(s.mode, "");
    assert!(!s.clock_alarm.active);
    assert_eq!(tray_state(Some(&s)), TrayState::Acquiring);
}

#[test]
fn anything_but_a_whole_200_status_is_offline() {
    let body_start = REAL_RESPONSE
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap()
        + 4;
    // Truncated body.
    assert!(parse_status_response(&REAL_RESPONSE[..body_start + 100]).is_none());
    // No header end.
    assert!(parse_status_response(b"HTTP/1.1 200 OK\r\nContent-Type: x").is_none());
    // Not 200, even with a valid status body.
    let body = &REAL_RESPONSE[body_start..];
    for head in [
        &b"HTTP/1.1 404 Not Found\r\n\r\n"[..],
        &b"HTTP/1.1 500 Internal Server Error\r\n\r\n"[..],
        &b"SPDY/3 200 OK\r\n\r\n"[..],
    ] {
        let mut raw = head.to_vec();
        raw.extend_from_slice(body);
        assert!(parse_status_response(&raw).is_none());
    }
    let mut whole = b"HTTP/1.0 200 OK\r\n\r\n".to_vec();
    whole.extend_from_slice(body);
    assert!(parse_status_response(&whole).is_some());
    // Not HTTP.
    assert!(parse_status_response(b"SSH-2.0-OpenSSH\r\n\r\n{}").is_none());
    // A required field missing (a foreign JSON).
    assert!(parse_status_response(b"HTTP/1.1 200 OK\r\n\r\n{\"mode\":\"LOCK\"}").is_none());
    // Empty.
    assert!(parse_status_response(b"").is_none());
}

/// Serve one connection with `answer`, after reading the request; return the request.
fn serve_once(answer: &'static [u8]) -> (SocketAddr, thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let n = conn.read(&mut buf).unwrap();
        // The client may hang up early (oversized answer): a failed write is fine.
        let _ = conn.write_all(answer);
        buf[..n].to_vec()
    });
    (addr, handle)
}

#[test]
fn fetch_reads_a_live_answer() {
    let (addr, server) = serve_once(REAL_RESPONSE);
    let s = fetch_status(addr, Duration::from_secs(2)).expect("fetch succeeds");
    assert_eq!(s.mode, "LOCK");
    let request = server.join().unwrap();
    assert_eq!(request, STATUS_REQUEST);
}

#[test]
fn fetch_of_an_error_answer_is_offline() {
    let (addr, server) = serve_once(b"HTTP/1.1 503 Service Unavailable\r\n\r\n{}");
    assert!(fetch_status(addr, Duration::from_secs(2)).is_none());
    server.join().unwrap();
}

#[test]
fn fetch_of_a_closed_port_is_offline() {
    let addr = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    assert!(fetch_status(addr, Duration::from_secs(1)).is_none());
}

#[test]
fn fetch_of_a_silent_server_is_offline_within_the_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(2000));
        drop(conn);
    });
    let start = Instant::now();
    assert!(fetch_status(addr, Duration::from_millis(200)).is_none());
    assert!(start.elapsed() < Duration::from_millis(1500));
    server.join().unwrap();
}

#[test]
fn fetch_refuses_an_oversized_answer() {
    static HUGE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    let huge: &'static [u8] = HUGE.get_or_init(|| {
        let mut v = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        v.resize(MAX_RESPONSE_BYTES + 10_000, b' ');
        v
    });
    let (addr, server) = serve_once(huge);
    assert!(fetch_status(addr, Duration::from_secs(2)).is_none());
    server.join().unwrap();
}

#[test]
fn fetch_gives_up_on_a_trickling_server_at_one_deadline() {
    // A sender that keeps each read alive (a byte every 100 ms) must not hold the poller
    // past the one deadline, whatever the per-read timeout would allow.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = conn.read(&mut buf);
        for b in REAL_RESPONSE.iter().take(40) {
            if conn.write_all(&[*b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    });
    let start = Instant::now();
    assert!(fetch_status(addr, Duration::from_millis(500)).is_none());
    assert!(start.elapsed() < Duration::from_millis(1500));
    server.join().unwrap();
}

#[test]
fn the_endpoint_port_comes_from_the_daemon_config() {
    let local = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
    assert_eq!(status_endpoint_from_config(None), local(8898));
    assert_eq!(
        status_endpoint_from_config(Some(r#"{"http_status":{"enabled":true,"port":9100}}"#)),
        local(9100)
    );
    // A config without the key, a bad value or broken JSON: the default.
    assert_eq!(
        status_endpoint_from_config(Some(r#"{"servo":{}}"#)),
        local(8898)
    );
    assert_eq!(
        status_endpoint_from_config(Some(r#"{"http_status":{"port":70000}}"#)),
        local(8898)
    );
    assert_eq!(
        status_endpoint_from_config(Some(r#"{"http_status":{"port":0}}"#)),
        local(8898)
    );
    assert_eq!(
        status_endpoint_from_config(Some(r#"{"http_status":{"port":"x"}}"#)),
        local(8898)
    );
    assert_eq!(status_endpoint_from_config(Some("{not json")), local(8898));
    assert_eq!(DEFAULT_STATUS_PORT, 8898);
}

#[test]
fn the_alarm_floor_is_the_daemon_floor() {
    assert_eq!(
        CLOCK_ALARM_TRAY_FLOOR_S,
        crate::clock_alarm::CLOCK_ALARM_INTERVAL_FLOOR_S
    );
}

/// The Windows tray's renderer before issue 132 (`generate_icon_full` in
/// `src/bin/tray.rs`, v1.17.0), verbatim except that it returns the buffer instead of
/// an `Icon`. The shared renderer must reproduce it byte for byte.
fn renderer_before_132(
    r: u8,
    g: u8,
    b: u8,
    pulse_intensity: f32,
    show_update_badge: bool,
) -> Vec<u8> {
    let width = 32;
    let height = 32;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);

    let cx = 16.0;
    let cy = 16.0;
    let inner_radius = 11.0;
    let outer_radius = 15.0;
    let ring_width = outer_radius - inner_radius;

    let badge_cx = 25.0;
    let badge_cy = 7.0;
    let badge_radius = 5.0;

    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - cx + 0.5;
            let dy = y as f32 - cy + 0.5;
            let dist = (dx * dx + dy * dy).sqrt();

            let badge_dx = x as f32 - badge_cx + 0.5;
            let badge_dy = y as f32 - badge_cy + 0.5;
            let badge_dist = (badge_dx * badge_dx + badge_dy * badge_dy).sqrt();

            if show_update_badge && badge_dist <= badge_radius {
                let mut alpha = 255u8;
                if badge_dist > badge_radius - 1.0 {
                    alpha = ((badge_radius - badge_dist) * 255.0).max(0.0) as u8;
                }
                rgba.push(255);
                rgba.push(152);
                rgba.push(0);
                rgba.push(alpha);
            } else if dist <= inner_radius {
                let mut alpha = 255u8;
                if dist > inner_radius - 1.0 {
                    alpha = ((inner_radius - dist) * 255.0).max(0.0) as u8;
                }
                rgba.push(r);
                rgba.push(g);
                rgba.push(b);
                rgba.push(alpha);
            } else if dist <= outer_radius && pulse_intensity > 0.01 {
                let ring_pos = (dist - inner_radius) / ring_width;
                let ring_alpha = ((1.0 - ring_pos) * pulse_intensity * 180.0) as u8;
                let ring_r = (r as f32 * 1.3).min(255.0) as u8;
                let ring_g = (g as f32 * 1.3).min(255.0) as u8;
                let ring_b = (b as f32 * 1.3).min(255.0) as u8;
                rgba.push(ring_r);
                rgba.push(ring_g);
                rgba.push(ring_b);
                rgba.push(ring_alpha);
            } else {
                rgba.push(0);
                rgba.push(0);
                rgba.push(0);
                rgba.push(0);
            }
        }
    }
    rgba
}

/// dsync#177 replaced the plain dot by a clock face on purpose: every pixel off the clock
/// hands (the face, its edge, the pulse ring, the badge, the transparent corners) is still
/// byte for byte the renderer before 132; only the hands differ.
#[test]
fn off_the_clock_hands_the_renderer_is_byte_identical_to_the_windows_one_before_132() {
    let colours = [
        RGB_OFFLINE,
        RGB_NTP_ONLY,
        RGB_NANO,
        RGB_LOCKED,
        RGB_ACQUIRING,
        RGB_UPDATE_BADGE,
    ];
    for rgb in colours {
        for pulse in [0.0f32, 0.01, 0.011, 0.3, 0.5, 0.77, 1.0] {
            for badge in [false, true] {
                let spec = IconSpec {
                    rgb,
                    pulse,
                    update_badge: badge,
                };
                let now = render_icon_rgba(&spec);
                let before = renderer_before_132(rgb[0], rgb[1], rgb[2], pulse, badge);
                assert_eq!(now.len(), before.len());
                let mut differ = 0;
                for i in 0..now.len() / 4 {
                    let (x, y) = ((i % 32) as f32 + 0.5, (i / 32) as f32 + 0.5);
                    if clock_hands_coverage(x, y) == 0.0 {
                        assert_eq!(
                            now[i * 4..i * 4 + 4],
                            before[i * 4..i * 4 + 4],
                            "{:?} px {}",
                            spec,
                            i
                        );
                    } else if now[i * 4..i * 4 + 4] != before[i * 4..i * 4 + 4] {
                        differ += 1;
                    }
                }
                // The hands are drawn (a white fill colour makes them invisible, by design).
                assert!(differ > 20, "{:?}: {} hand pixels differ", spec, differ);
            }
        }
    }
}

/// dsync#129: a lock on the fallback time source has its own state and colour, never the green
/// of a PTP lock, whatever `is_locked` says.
#[test]
fn a_fallback_lock_never_reads_as_a_ptp_lock_129() {
    let s = status("FALLBACK", true, true, 2.0);
    assert_eq!(tray_state(Some(&s)), TrayState::Fallback);
    let icon = icon_spec(Some(&s), false);
    assert_eq!(icon.rgb, RGB_FALLBACK);
    assert_ne!(icon.rgb, RGB_LOCKED);
    assert_eq!(TrayState::Fallback.label(), "FALLBACK");
    assert_eq!(
        status_texts(&s, "1.33.0").mode_line,
        "Mode: FALLBACK | Adj: +0.0ppm"
    );
    assert!(offline_ended_message(&s).contains("fallback"));
    assert_eq!(
        offline_ended_message(&status("LOCK", true, true, 0.0)),
        "PTP restored - resuming PTP sync"
    );
}

// ---------------------------------------------------------------------------
// dsync#177: the clock glyph
// ---------------------------------------------------------------------------

/// All state colours the face takes.
const STATE_COLOURS: [[u8; 3]; 6] = [
    RGB_OFFLINE,
    RGB_NTP_ONLY,
    RGB_NANO,
    RGB_FALLBACK,
    RGB_LOCKED,
    RGB_ACQUIRING,
];

/// The icon is a clock, not a plain dot: white hands to 12 and to 3 on the state-coloured
/// face, for every state colour.
#[test]
fn the_icon_is_a_clock_with_white_hands_on_the_state_colour_177() {
    for rgb in STATE_COLOURS {
        let rgba = render_icon_rgba(&IconSpec::plain(rgb));
        // The hub, the minute hand (up) and the hour hand (right) are solid white.
        for (x, y) in [(15, 15), (16, 16), (15, 9), (16, 10), (19, 15), (20, 16)] {
            assert_eq!(
                pixel(&rgba, x, y),
                [255, 255, 255, 255],
                "{:?} ({}, {})",
                rgb,
                x,
                y
            );
        }
        // No hand to the left or downward: the face keeps the state colour there.
        for (x, y) in [(10, 15), (15, 21), (10, 21), (21, 10)] {
            assert_eq!(
                pixel(&rgba, x, y),
                [rgb[0], rgb[1], rgb[2], 255],
                "{:?} ({}, {})",
                rgb,
                x,
                y
            );
        }
        // The hands stay inside the face: nothing white beyond its edge.
        for y in 0..32 {
            for x in 0..32 {
                let (dx, dy) = (x as f32 + 0.5 - 16.0, y as f32 + 0.5 - 16.0);
                if (dx * dx + dy * dy).sqrt() > 11.0 {
                    assert_eq!(pixel(&rgba, x, y)[3], 0, "{:?} ({}, {})", rgb, x, y);
                }
            }
        }
    }
}

/// Box-downscale the 32 px icon to 16 px (what Windows and GNOME do for a small tray).
fn downscale_16(rgba: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::with_capacity(16 * 16);
    for y in 0..16 {
        for x in 0..16 {
            let mut acc = [0u32; 4];
            for (sx, sy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = pixel(rgba, 2 * x + sx, 2 * y + sy);
                for c in 0..4 {
                    acc[c] += p[c] as u32;
                }
            }
            out.push(acc.map(|a| (a / 4) as u8));
        }
    }
    out
}

/// At 16 px the clock still reads: an "L" of near-white hand pixels (minute up, hour
/// right) and a face that keeps the state colour around it.
#[test]
fn the_clock_still_reads_at_16_px_177() {
    for rgb in STATE_COLOURS {
        let small = downscale_16(&render_icon_rgba(&IconSpec::plain(rgb)));
        let at = |x: usize, y: usize| small[y * 16 + x];
        let whitish = |p: [u8; 4]| p[3] == 255 && p[0] >= 200 && p[1] >= 200 && p[2] >= 200;
        // Minute hand: column 7..8 from row 4 to the hub; hour hand: row 7..8 to column 10.
        for y in 4..8 {
            assert!(
                whitish(at(7, y)) || whitish(at(8, y)),
                "{:?} minute row {}",
                rgb,
                y
            );
        }
        for x in 8..11 {
            assert!(
                whitish(at(x, 7)) || whitish(at(x, 8)),
                "{:?} hour col {}",
                rgb,
                x
            );
        }
        // The face quadrants without a hand keep the exact state colour.
        for (x, y) in [(5, 11), (5, 10), (10, 4), (10, 5), (4, 5), (10, 10)] {
            assert_eq!(
                at(x, y),
                [rgb[0], rgb[1], rgb[2], 255],
                "{:?} ({}, {})",
                rgb,
                x,
                y
            );
        }
    }
}

/// The hands' coverage: full on the stroke, anti-aliased one pixel at its edge, none off it.
#[test]
fn clock_hands_coverage_is_a_round_capped_stroke_177() {
    assert_eq!(clock_hands_coverage(16.0, 16.0), 1.0);
    assert_eq!(clock_hands_coverage(16.0, 7.5), 1.0);
    assert_eq!(clock_hands_coverage(21.5, 16.0), 1.0);
    // 1.5 px off the minute hand: still full; 2 px off: half covered.
    assert_eq!(clock_hands_coverage(14.5, 12.0), 1.0);
    assert!((clock_hands_coverage(14.0, 12.0) - 0.5).abs() < 1e-6);
    // 2.5 px or more off any hand: nothing.
    assert_eq!(clock_hands_coverage(13.5, 12.0), 0.0);
    assert_eq!(clock_hands_coverage(16.0, 4.9), 0.0);
    assert_eq!(clock_hands_coverage(24.1, 16.0), 0.0);
    assert_eq!(clock_hands_coverage(10.0, 22.0), 0.0);
}

#[test]
fn every_action_counts_under_a_valid_id_of_its_own_228() {
    let ids: Vec<_> = [
        Action::RestartService,
        Action::StopService,
        Action::OpenLogFile,
        Action::ViewLiveLog,
        Action::EditConfiguration,
        Action::Upgrade,
        Action::Quit,
    ]
    .map(Action::control)
    .to_vec();
    assert_eq!(
        ids,
        [
            "restart_service",
            "start_stop_service",
            "open_log_file",
            "view_live_log",
            "edit_configuration",
            "check_for_updates",
            "quit"
        ],
        "the daemon's counts go on under the ids they have"
    );
    assert!(ids.iter().all(|id| crate::ui_usage::valid_id(id)));
    // One line of the menu, whose text follows the service.
    assert_eq!(
        Action::StartService.control(),
        Action::StopService.control()
    );
}

/// What the notifications say for one reading after another.
fn told(readings: &[Option<TrayStatus>]) -> Vec<Vec<String>> {
    let (mut notices, start) = (Notices::default(), Instant::now());
    let each = readings.iter().zip(0..).map(|(reading, i)| {
        let now = start + Duration::from_secs(2 * i);
        let told = notices.read(reading.as_ref(), now);
        told.into_iter().map(|n| n.text).collect()
    });
    each.collect()
}

#[test]
fn a_tray_that_starts_says_nothing_whatever_it_finds_249() {
    let ntp_failed = TrayStatus {
        ntp_failed: true,
        ..status("NTP-only", false, false, 0.0)
    };
    let quiet: &[&[String]] = &[&[], &[]];
    assert_eq!(told(&[Some(ntp_failed.clone()), Some(ntp_failed)]), quiet);
    // Started before the service: no "connected" for the first status, and no "offline" either.
    assert_eq!(told(&[None, Some(status("LOCK", true, true, 0.0))]), quiet);
}

#[test]
fn the_service_going_and_coming_is_told_once_249() {
    let up = || Some(status("LOCK", true, true, 0.0));
    let told = told(&[up(), None, None, up(), up()]);
    let expected: &[&[&str]] = &[&[], &["Service offline"], &[], &["Service connected"], &[]];
    assert_eq!(told, expected);
}

#[test]
fn ptp_and_ntp_are_told_when_they_change_249() {
    let reading = |mode, ntp_failed| {
        Some(TrayStatus {
            ntp_failed,
            ..status(mode, mode != "NTP-only", true, 0.0)
        })
    };
    let told = told(&[
        reading("LOCK", false),
        reading("NANO", false),
        reading("NTP-only", false),
        reading("NTP-only", false),
        reading("LOCK", false),
        reading("NTP-only", false),
        reading("FALLBACK", false),
        reading("LOCK", true),
        reading("LOCK", false),
        // Both at once: the date alone.
        reading("NTP-only", true),
    ]);
    let expected: &[&[&str]] = &[
        &[],
        &[],
        &["PTP offline - running NTP-only sync"],
        &[],
        &["PTP restored - resuming PTP sync"],
        &["PTP offline - running NTP-only sync"],
        &["No PTP leader - on the dsync fallback time source"],
        &["UTC alignment stale - NTP not tracking"],
        &["UTC alignment restored"],
        &["UTC alignment stale - NTP not tracking"],
    ];
    assert_eq!(told, expected);
}

#[test]
fn a_standing_clock_alarm_is_told_at_the_start_under_its_own_title_249() {
    let reading = |active, since| TrayStatus {
        clock_alarm: alarm(active, since),
        clock_alarm_interval_s: 60,
        ..status("LOCK", true, true, 0.0)
    };
    let (mut notices, now) = (Notices::default(), Instant::now());
    let first = notices.read(Some(&reading(true, Some(100))), now);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].title, CLOCK_ALARM_TITLE);
    assert!(notices
        .read(Some(&reading(true, Some(100))), now)
        .is_empty());
    let cleared = notices.read(Some(&reading(false, None)), now);
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].text, CLOCK_RESTORED_MESSAGE);
}

#[test]
fn automation_turns_usage_reporting_off_228() {
    assert!(usage_enabled(None));
    assert!(usage_enabled(Some("on")));
    for off in ["off", "OFF", "0", "false", " off "] {
        assert!(!usage_enabled(Some(off)), "{off}");
    }
}

#[test]
fn the_usage_request_is_a_guarded_loopback_post_228() {
    let req = usage_request("quit", SocketAddr::from(([127, 0, 0, 1], 8898)));
    assert_eq!(
        crate::ui_usage::route(&req),
        crate::ui_usage::UsageRoute::Record
    );
    assert!(crate::date_step_trigger::has_loopback_host(&req));
    assert!(crate::date_step_trigger::has_header(
        &req,
        crate::ui_usage::USAGE_HEADER
    ));
    assert_eq!(
        crate::ui_usage::parse_post(&req).unwrap(),
        ("quit".to_string(), "click".to_string())
    );
}

#[test]
fn a_tray_click_reaches_the_daemons_usage_summary_228() {
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(crate::ui_usage::UsageStore::load(Some(
        dir.path().join("ui-usage.json"),
    )));
    let addr = SocketAddr::from(([127, 0, 0, 1], free_port()));
    crate::http_status::start_http_status_server(
        std::sync::Arc::new(std::sync::RwLock::new(crate::status::SyncStatus::default())),
        addr.port(),
        None,
        Some(store.clone()),
        None,
    );
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        post_usage(addr, Action::ViewLiveLog.control(), Duration::from_secs(2)),
        Ok(204)
    );
    assert_eq!(
        store.summary()["controls"][Action::ViewLiveLog.control()]["count"],
        1
    );
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
