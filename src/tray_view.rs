//! The tray's platform-neutral view of the daemon status (dsync#132).
//!
//! `dsync-tray` reads the status over the named pipe `\\.\pipe\dsync` on Windows and over the
//! daemon's HTTP endpoint `127.0.0.1:8898/status` on Linux; the icon itself is `wstack-tray`'s
//! (dsync#249). Both systems draw the SAME icon with the SAME colour for the same clock state and
//! show the same status lines, so every decision that does not need a window system lives here,
//! once, with its unit tests:
//!
//! - [`TrayStatus`]: the subset of `/status` the tray reads (serde defaults let an
//!   older daemon's JSON parse);
//! - [`tray_state`] + [`icon_spec`]: the clock state and the icon colour, pulse ring and
//!   update badge for it; no status (daemon unreachable) is always the red offline icon,
//!   never a stale green;
//! - [`SteadyIcon`]: keeps the picture while only the drift wavers (dsync#256);
//! - [`render_icon_rgba`]: the 32x32 RGBA pixels of that icon, a clock face (dsync#177);
//! - [`status_texts`] / [`offline_texts`]: the tooltip and the read-only menu lines;
//! - [`Notices`]: what the Windows tray notifies about, with [`ClockAlarmCadence`] for the
//!   dsync#114 NO PTP CLOCK balloon (the Linux daemon already `notify-send`s it itself);
//! - [`Action`]: what a menu line does, and the id its clicks are counted under (dsync#228);
//! - [`fetch_status`]: one HTTP/1.0 GET of the status endpoint with plain `std::net`
//!   (the Linux shell's transport), bounded by one deadline; any failure reads as offline;
//! - [`status_endpoint_from_config`]: the endpoint port read from the daemon's own
//!   `config.json` (`http_status.port`, default 8898).

use crate::clock_alarm::{
    compose_message, ClockAlarmStatus, CLOCK_ALARM_INTERVAL_FLOOR_S, CLOCK_ALARM_TITLE,
};
use serde::Deserialize;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Width and height of the tray icon in pixels.
pub const ICON_SIZE: u32 = 32;

/// Offline: the daemon does not answer (danger red).
pub const RGB_OFFLINE: [u8; 3] = [220, 53, 69];
/// NTP-only: PTP lost, the date kept by NTP alone (orange).
pub const RGB_NTP_ONLY: [u8; 3] = [255, 152, 0];
/// NANO: ultra-precise PTP lock (cyan).
pub const RGB_NANO: [u8; 3] = [0, 188, 212];
/// LOCK: PTP-locked (green).
pub const RGB_LOCKED: [u8; 3] = [40, 167, 69];
/// FALLBACK (dsync#129): on the dsync fallback time source, no PTP leader exists (purple):
/// never the green of a PTP lock.
pub const RGB_FALLBACK: [u8; 3] = [111, 66, 193];
/// Acquiring / settled but not locked (yellow).
pub const RGB_ACQUIRING: [u8; 3] = [255, 193, 7];
/// The update badge dot (orange).
pub const RGB_UPDATE_BADGE: [u8; 3] = [255, 152, 0];

/// The daemon's default HTTP status port (`config::HttpStatusConfig`, `http_status.rs`).
pub const DEFAULT_STATUS_PORT: u16 = 8898;

/// dsync#147: the daemon's state directory as the tray sees it — the new one, else the legacy
/// one used in place (`crate::state_dir`), else the new path (nothing installed yet). The tray
/// never creates it.
pub fn state_dir_path() -> std::path::PathBuf {
    crate::state_dir::existing_platform()
        .unwrap_or_else(|| std::path::PathBuf::from(crate::state_dir::NEW_DIR))
}

/// The daemon's config file, read for a non-default `http_status.port`.
pub fn config_path() -> std::path::PathBuf {
    state_dir_path().join("config.json")
}

/// The daemon's Windows service log.
pub fn log_path() -> std::path::PathBuf {
    state_dir_path().join("dsync.log")
}

/// The one request the Linux tray sends. HTTP/1.0: the server answers and closes.
pub const STATUS_REQUEST: &[u8] = b"GET /status HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n";

/// The most bytes [`fetch_status`] keeps from one answer (the status JSON is ~2 KiB).
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// The balloon text shown once when the NO PTP CLOCK alarm clears.
pub const CLOCK_RESTORED_MESSAGE: &str = "grandmaster clock restored — PTP re-locked";

/// The fastest the clock-alarm balloon repeats, whatever the daemon publishes.
pub const CLOCK_ALARM_TRAY_FLOOR_S: u64 = CLOCK_ALARM_INTERVAL_FLOOR_S;

fn default_clock_alarm_interval_s() -> u64 {
    60
}

/// The part of the daemon's `/status` JSON the tray reads. Field names and defaults
/// match `status::SyncStatus`; the fields without a default are required, as they
/// always were for the Windows tray.
#[derive(Deserialize, Debug, Clone, Default, PartialEq)]
pub struct TrayStatus {
    pub offset_ns: i64,
    pub drift_ppm: f64,
    #[serde(rename = "gm_uuid")]
    pub _gm_uuid: Option<[u8; 6]>,
    /// IP address of the PTP grandmaster device.
    #[serde(default)]
    pub gm_source_ip: Option<std::net::Ipv4Addr>,
    pub settled: bool,
    #[serde(rename = "updated_ts")]
    pub _updated_ts: u64,
    #[serde(default)]
    pub is_locked: bool,
    #[serde(default)]
    pub smoothed_rate_ppm: f64,
    #[serde(default)]
    pub ntp_offset_us: i64,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub ntp_failed: bool,
    #[serde(default)]
    pub accumulated_phase_us: f64,
    /// dsync#114: the NO PTP CLOCK alarm snapshot.
    #[serde(default)]
    pub clock_alarm: ClockAlarmStatus,
    #[serde(default = "default_clock_alarm_interval_s")]
    pub clock_alarm_interval_s: u64,
}

/// The clock state the icon shows, in decision order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayState {
    /// No status: the daemon is stopped or does not answer.
    Offline,
    /// `mode == "NTP-only"`: PTP is gone.
    NtpOnly,
    /// `mode == "NANO"`.
    Nano,
    /// `mode == "FALLBACK"` (dsync#129): the fallback time source, or locked to it.
    Fallback,
    /// `is_locked`.
    Locked,
    /// Settled but not locked.
    Settled,
    /// Not settled yet.
    Acquiring,
}

impl TrayState {
    /// A short name for log lines.
    pub fn label(self) -> &'static str {
        match self {
            TrayState::Offline => "OFFLINE",
            TrayState::NtpOnly => "NTP-only",
            TrayState::Nano => "NANO",
            TrayState::Fallback => "FALLBACK",
            TrayState::Locked => "LOCK",
            TrayState::Settled => "SETTLED",
            TrayState::Acquiring => "ACQUIRING",
        }
    }
}

/// The clock state of one status reading (`None` = offline).
pub fn tray_state(status: Option<&TrayStatus>) -> TrayState {
    match status {
        None => TrayState::Offline,
        Some(s) if s.mode == "NTP-only" => TrayState::NtpOnly,
        Some(s) if s.mode == "NANO" => TrayState::Nano,
        Some(s) if s.mode == "FALLBACK" => TrayState::Fallback,
        Some(s) if s.is_locked => TrayState::Locked,
        Some(s) if s.settled => TrayState::Settled,
        Some(_) => TrayState::Acquiring,
    }
}

/// What to draw: the fill colour, the pulse ring strength (0 = no ring, 1 = full) and
/// the update badge.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IconSpec {
    pub rgb: [u8; 3],
    pub pulse: f32,
    pub update_badge: bool,
}

impl IconSpec {
    /// A plain icon: no ring, no badge.
    pub fn plain(rgb: [u8; 3]) -> Self {
        IconSpec {
            rgb,
            pulse: 0.0,
            update_badge: false,
        }
    }

    /// The icon shown before the first status arrives (yellow, connecting).
    pub fn connecting() -> Self {
        IconSpec::plain(RGB_ACQUIRING)
    }
}

/// The icon for one status reading (`None` = offline, always red, never a stale state).
///
/// The pulse ring grows with the smoothed drift rate: `|rate| / 20` when locked,
/// `|rate| / 5` in NANO, at least 0.3 while settled but not locked, none otherwise.
pub fn icon_spec(status: Option<&TrayStatus>, update_badge: bool) -> IconSpec {
    let rate = status.map(|s| s.smoothed_rate_ppm.abs()).unwrap_or(0.0);
    let pulse = (rate / 20.0).min(1.0) as f32;
    let (rgb, pulse) = match tray_state(status) {
        TrayState::Offline => (RGB_OFFLINE, 0.0),
        TrayState::NtpOnly => (RGB_NTP_ONLY, 0.0),
        TrayState::Nano => (RGB_NANO, (rate / 5.0).min(1.0) as f32),
        TrayState::Locked => (RGB_LOCKED, pulse),
        TrayState::Fallback => (RGB_FALLBACK, pulse),
        TrayState::Settled => (RGB_ACQUIRING, pulse.max(0.3)),
        TrayState::Acquiring => (RGB_ACQUIRING, 0.0),
    };
    IconSpec {
        rgb,
        pulse,
        update_badge,
    }
}

/// How far the ring has to be from the one shown, as a part of its full strength, before it is
/// another ring to a person (dsync#256).
pub const RING_CLEAR: f32 = 0.2;
/// And for how long, in three of four readings: one that spikes neither moves nor holds it.
pub const RING_STAYS: Duration = Duration::from_secs(30);

/// The icon between two readings (dsync#256). Another clock state or update badge shows at once.
/// The drift is never still, so the ring moves only when it is clearly another one and stays so.
#[derive(Default)]
pub struct SteadyIcon {
    shown: Option<(TrayState, IconSpec)>,
    /// The rings read in the last [`RING_STAYS`], and the one before them. It starts anew with each
    /// picture.
    read: VecDeque<(Instant, f32)>,
}

impl SteadyIcon {
    /// What to draw after this reading.
    pub fn next(
        &mut self,
        status: Option<&TrayStatus>,
        update_badge: bool,
        now: Instant,
    ) -> IconSpec {
        let state = tray_state(status);
        let read = icon_spec(status, update_badge);
        let shown = match self.shown {
            Some((before, shown)) if before == state && shown.update_badge == update_badge => shown,
            _ => return self.show(state, read),
        };
        self.read.push_back((now, read.pulse));
        let is_old = |(at, _): &(Instant, f32)| now.duration_since(*at) >= RING_STAYS;
        while self.read.get(1).is_some_and(is_old) {
            self.read.pop_front();
        }
        if !self.read.front().is_some_and(is_old) {
            return shown;
        }
        let mut rings: Vec<f32> = self.read.iter().map(|(_, ring)| *ring).collect();
        let most = |far: usize| far * 4 >= rings.len() * 3;
        let stronger = rings.iter().filter(|r| **r - shown.pulse >= RING_CLEAR);
        let weaker = rings.iter().filter(|r| shown.pulse - **r >= RING_CLEAR);
        if !most(stronger.count()) && !most(weaker.count()) {
            return shown;
        }
        rings.sort_by(f32::total_cmp);
        let pulse = rings[rings.len() / 2];
        self.show(state, IconSpec { pulse, ..read })
    }

    fn show(&mut self, state: TrayState, spec: IconSpec) -> IconSpec {
        self.read.clear();
        self.shown = Some((state, spec));
        spec
    }
}

/// The clock glyph's centre on the 32 px icon (dsync#177).
pub const CLOCK_CENTRE: (f32, f32) = (16.0, 16.0);
/// The minute hand's tip: straight up, to 12.
pub const CLOCK_MINUTE_TIP: (f32, f32) = (16.0, 7.5);
/// The hour hand's tip: to the right, to 3.
pub const CLOCK_HOUR_TIP: (f32, f32) = (21.5, 16.0);
/// Half the width of a clock hand: 4 px wide on 32 px, on whole 2 px blocks around the
/// centre, so a 16 px downscale keeps each hand 2 px of solid white.
pub const CLOCK_HAND_HALF_WIDTH: f32 = 2.0;

/// How much of the white clock hands covers the point (`px`, `py`), 0..=1 (dsync#177).
///
/// Each hand is a round-capped stroke from the centre to its tip; the coverage is full
/// within half a pixel inside the stroke edge and fades to 0 over one pixel, like the
/// circle edges.
pub fn clock_hands_coverage(px: f32, py: f32) -> f32 {
    let d = segment_distance((px, py), CLOCK_CENTRE, CLOCK_MINUTE_TIP).min(segment_distance(
        (px, py),
        CLOCK_CENTRE,
        CLOCK_HOUR_TIP,
    ));
    (CLOCK_HAND_HALF_WIDTH + 0.5 - d).clamp(0.0, 1.0)
}

/// Distance from `p` to the segment `a`-`b`.
fn segment_distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let (apx, apy) = (p.0 - a.0, p.1 - a.1);
    let len2 = abx * abx + aby * aby;
    let t = if len2 > 0.0 {
        ((apx * abx + apy * aby) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (dx, dy) = (apx - t * abx, apy - t * aby);
    (dx * dx + dy * dy).sqrt()
}

/// The 32x32 RGBA pixels (row-major, 4 bytes each) of an icon: a clock face (dsync#177)
/// — a filled circle in the state colour with white hands at 3 o'clock — an optional
/// pulsing ring fading outward in a brighter tint of the fill, and an optional orange
/// update badge in the top-right corner. Anti-aliased one pixel at each edge.
pub fn render_icon_rgba(spec: &IconSpec) -> Vec<u8> {
    let [r, g, b] = spec.rgb;
    let size = ICON_SIZE as usize;
    let mut rgba = Vec::with_capacity(size * size * 4);

    let cx = 16.0f32;
    let cy = 16.0f32;
    let inner_radius = 11.0f32;
    let outer_radius = 15.0f32;
    let ring_width = outer_radius - inner_radius;

    let badge_cx = 25.0f32;
    let badge_cy = 7.0f32;
    let badge_radius = 5.0f32;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - cx + 0.5;
            let dy = y as f32 - cy + 0.5;
            let dist = (dx * dx + dy * dy).sqrt();

            let badge_dx = x as f32 - badge_cx + 0.5;
            let badge_dy = y as f32 - badge_cy + 0.5;
            let badge_dist = (badge_dx * badge_dx + badge_dy * badge_dy).sqrt();

            if spec.update_badge && badge_dist <= badge_radius {
                let mut alpha = 255u8;
                if badge_dist > badge_radius - 1.0 {
                    alpha = ((badge_radius - badge_dist) * 255.0).max(0.0) as u8;
                }
                let [br, bg, bb] = RGB_UPDATE_BADGE;
                rgba.extend_from_slice(&[br, bg, bb, alpha]);
            } else if dist <= inner_radius {
                let mut alpha = 255u8;
                if dist > inner_radius - 1.0 {
                    alpha = ((inner_radius - dist) * 255.0).max(0.0) as u8;
                }
                // dsync#177: the white clock hands on the state-coloured face.
                let hand = clock_hands_coverage(x as f32 + 0.5, y as f32 + 0.5);
                let mix = |c: u8| (c as f32 + (255.0 - c as f32) * hand).round() as u8;
                rgba.extend_from_slice(&[mix(r), mix(g), mix(b), alpha]);
            } else if dist <= outer_radius && spec.pulse > 0.01 {
                let ring_pos = (dist - inner_radius) / ring_width;
                let ring_alpha = ((1.0 - ring_pos) * spec.pulse * 180.0) as u8;
                let ring_r = (r as f32 * 1.3).min(255.0) as u8;
                let ring_g = (g as f32 * 1.3).min(255.0) as u8;
                let ring_b = (b as f32 * 1.3).min(255.0) as u8;
                rgba.extend_from_slice(&[ring_r, ring_g, ring_b, ring_alpha]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    rgba
}

/// The tooltip and the three read-only menu lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayTexts {
    pub tooltip: String,
    pub status_line: String,
    pub mode_line: String,
    pub gm_line: String,
}

/// The mode name shown: the daemon's `mode`, or LOCK / ACQ from an older daemon that
/// does not publish one.
pub fn mode_name(status: &TrayStatus) -> &str {
    if status.mode.is_empty() {
        if status.is_locked {
            "LOCK"
        } else {
            "ACQ"
        }
    } else {
        &status.mode
    }
}

/// The texts for a status reading.
pub fn status_texts(status: &TrayStatus, version: &str) -> TrayTexts {
    let mode = mode_name(status);
    let drift = format!("{:+.1}us/s", status.smoothed_rate_ppm);
    let phase = if status.accumulated_phase_us.abs() > 10.0 {
        format!("\nAccum. Phase: {:+.0}us", status.accumulated_phase_us)
    } else {
        String::new()
    };
    let gm = match &status.gm_source_ip {
        Some(ip) => format!("\nPTP Master: {}", ip),
        None => String::new(),
    };
    let tooltip = format!(
        "dsync v{}\nMode: {} | Drift: {}\nFreq Adj: {:+.1}ppm\nNTP Offset: {:+}us{}{}",
        version, mode, drift, status.drift_ppm, status.ntp_offset_us, phase, gm
    );
    TrayTexts {
        tooltip,
        status_line: format!("{} | Drift: {}", mode, drift),
        mode_line: format!("Mode: {} | Adj: {:+.1}ppm", mode, status.drift_ppm),
        gm_line: match &status.gm_source_ip {
            Some(ip) => format!("PTP Master: {}", ip),
            None => "PTP Master: --".to_string(),
        },
    }
}

/// The toast when the NTP-only state ends: PTP is back, or (dsync#129) the node now runs on the
/// dsync fallback time source, which is NOT PTP.
pub fn offline_ended_message(status: &TrayStatus) -> &'static str {
    if status.mode == "FALLBACK" {
        "No PTP leader - on the dsync fallback time source"
    } else {
        "PTP restored - resuming PTP sync"
    }
}

/// The texts until the first reading.
pub fn connecting_texts(version: &str) -> TrayTexts {
    TrayTexts {
        tooltip: format!("dsync v{} - Connecting...", version),
        status_line: "Status: Connecting...".to_string(),
        mode_line: "Mode: --".to_string(),
        gm_line: "PTP Master: --".to_string(),
    }
}

/// The texts while the daemon does not answer.
pub fn offline_texts(version: &str) -> TrayTexts {
    TrayTexts {
        tooltip: format!("dsync v{}\nService Offline", version),
        status_line: "Service Offline".to_string(),
        mode_line: "--".to_string(),
        gm_line: "PTP Master: --".to_string(),
    }
}

/// What the clock-alarm cadence asks the tray to show for one status reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlarmAction {
    /// Nothing to show.
    Quiet,
    /// Raise the NO PTP CLOCK notification with this text.
    Raise(String),
    /// The alarm just cleared: one reassuring notification ([`CLOCK_RESTORED_MESSAGE`]).
    Cleared,
}

/// The dsync#114 balloon cadence: while the alarm is active, one notification per
/// interval (floored at [`CLOCK_ALARM_TRAY_FLOOR_S`]) and at once when a new episode
/// starts; one "restored" notification when it clears. Timing uses the monotonic
/// [`Instant`] the caller passes (the daemon steps the wall clock).
#[derive(Debug, Default, Clone)]
pub struct ClockAlarmCadence {
    last_raise: Option<Instant>,
    since: Option<u64>,
}

impl ClockAlarmCadence {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decide for one status reading.
    pub fn decide(
        &mut self,
        alarm: &ClockAlarmStatus,
        interval_s: u64,
        now: Instant,
    ) -> AlarmAction {
        if alarm.active {
            let interval = Duration::from_secs(interval_s.max(CLOCK_ALARM_TRAY_FLOOR_S));
            let episode_changed = self.since != alarm.since;
            let due = match self.last_raise {
                None => true,
                Some(t) => now.duration_since(t) >= interval,
            };
            if episode_changed || due {
                self.last_raise = Some(now);
                self.since = alarm.since;
                return AlarmAction::Raise(compose_message(&alarm.reason, alarm.since));
            }
            AlarmAction::Quiet
        } else if self.since.is_some() || self.last_raise.is_some() {
            self.last_raise = None;
            self.since = None;
            AlarmAction::Cleared
        } else {
            AlarmAction::Quiet
        }
    }
}

/// One notification to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: &'static str,
    pub text: String,
}

/// The Windows tray's notifications: told every reading, it answers what changed. The first status
/// is where it starts from, so a tray that has just started says nothing but a standing clock
/// alarm. A change of the lock or of NANO is the icon's colour alone.
#[derive(Debug, Default)]
pub struct Notices {
    online: bool,
    /// `ntp_failed` and "NTP-only" of the last status, `None` before the first.
    last: Option<(bool, bool)>,
    alarm: ClockAlarmCadence,
}

impl Notices {
    /// `None` = the daemon does not answer.
    pub fn read(&mut self, status: Option<&TrayStatus>, now: Instant) -> Vec<Notice> {
        let mut notices = Vec::new();
        let mut tell = |title, text: &str| {
            notices.push(Notice {
                title,
                text: text.to_string(),
            })
        };
        let was_online = std::mem::replace(&mut self.online, status.is_some());
        let Some(status) = status else {
            if was_online {
                tell("dsync", "Service offline");
            }
            return notices;
        };
        let ntp_only = tray_state(Some(status)) == TrayState::NtpOnly;
        if let Some((ntp_failed_before, ntp_only_before)) =
            self.last.replace((status.ntp_failed, ntp_only))
        {
            // One of them for one reading: a lost date says more than the state of PTP.
            match (status.ntp_failed, ntp_failed_before) {
                // #68: also a node that measures nothing any more, so not "server unreachable".
                (true, false) => tell("dsync", "UTC alignment stale - NTP not tracking"),
                (false, true) => tell("dsync", "UTC alignment restored"),
                _ => match (ntp_only, ntp_only_before) {
                    (true, false) => tell("dsync", "PTP offline - running NTP-only sync"),
                    (false, true) => tell("dsync", offline_ended_message(status)),
                    _ => {}
                },
            }
            if !was_online {
                tell("dsync", "Service connected");
            }
        }
        match self
            .alarm
            .decide(&status.clock_alarm, status.clock_alarm_interval_s, now)
        {
            AlarmAction::Raise(message) => tell(CLOCK_ALARM_TITLE, &message),
            AlarmAction::Cleared => tell("dsync", CLOCK_RESTORED_MESSAGE),
            AlarmAction::Quiet => {}
        }
        notices
    }
}

/// Parse one raw HTTP answer of the status endpoint. Anything but a `200` with a status
/// JSON body (another code, no header end, a truncated or foreign body) is `None`.
pub fn parse_status_response(raw: &[u8]) -> Option<TrayStatus> {
    let header_end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..header_end]).ok()?;
    let mut status_line = head.lines().next()?.split_whitespace();
    let version = status_line.next()?;
    let code = status_line.next()?;
    if !version.starts_with("HTTP/1.") || code != "200" {
        return None;
    }
    serde_json::from_slice(&raw[header_end + 4..]).ok()
}

/// One GET of the status endpoint at `addr`: the connect is bounded by `timeout`, and the
/// write plus the whole read by one more `timeout` (a slow sender cannot stretch it). Any
/// failure is `None`: the caller shows offline, never a stale state.
pub fn fetch_status(addr: SocketAddr, timeout: Duration) -> Option<TrayStatus> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let deadline = Instant::now() + timeout;
    stream.set_write_timeout(Some(timeout)).ok()?;
    stream.write_all(STATUS_REQUEST).ok()?;

    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.len() > MAX_RESPONSE_BYTES {
                    return None;
                }
            }
            // The server closes right after its answer; a reset or a timeout after the
            // body leaves what arrived, which the JSON parse below accepts only if whole.
            Err(_) => break,
        }
    }
    parse_status_response(&raw)
}

/// The status endpoint on loopback for a daemon config: `http_status.port` from the
/// daemon's `config.json` text, or [`DEFAULT_STATUS_PORT`] when the config is absent,
/// unreadable or has no valid port.
pub fn status_endpoint_from_config(config_json: Option<&str>) -> SocketAddr {
    let port = config_json
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|v| v.get("http_status")?.get("port")?.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .unwrap_or(DEFAULT_STATUS_PORT);
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// What a clickable menu line does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    RestartService,
    StopService,
    StartService,
    OpenLogFile,
    ViewLiveLog,
    EditConfiguration,
    Upgrade,
    Quit,
}

impl Action {
    /// The stable id its clicks are counted under (dsync#228, the fleet's UI-usage rule). Stop and
    /// Start are one control: one line of the menu, whose text follows the service.
    pub fn control(self) -> &'static str {
        match self {
            Action::RestartService => "restart_service",
            Action::StopService | Action::StartService => "start_stop_service",
            Action::OpenLogFile => "open_log_file",
            Action::ViewLiveLog => "view_live_log",
            Action::EditConfiguration => "edit_configuration",
            Action::Upgrade => "check_for_updates",
            Action::Quit => "quit",
        }
    }
}

/// Usage reporting is on unless `DSYNC_UI_USAGE` is `off` / `0` / `false` (automation and
/// test runs set it, so their clicks never count).
pub fn usage_enabled(env_value: Option<&str>) -> bool {
    !matches!(
        env_value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("off" | "0" | "false")
    )
}

/// The raw `POST /ui-usage` request for one click on `control`.
pub fn usage_request(control: &str, addr: SocketAddr) -> Vec<u8> {
    let body = serde_json::json!({ "control": control, "action": "click" }).to_string();
    format!(
        "POST /ui-usage HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Dsync-Usage: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        addr.port(),
        body.len(),
        body
    )
    .into_bytes()
}

/// Send one click to the daemon at `addr`, bounded by `timeout` per step. `Ok(code)` is the
/// HTTP status (204 = recorded), `Err` a transport failure. The caller logs either.
pub fn post_usage(addr: SocketAddr, control: &str, timeout: Duration) -> Result<u16, String> {
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect: {}", e))?;
    stream
        .set_write_timeout(Some(timeout))
        .and_then(|_| stream.set_read_timeout(Some(timeout)))
        .map_err(|e| format!("timeouts: {}", e))?;
    stream
        .write_all(&usage_request(control, addr))
        .map_err(|e| format!("write: {}", e))?;
    let mut head = [0u8; 64];
    let n = stream.read(&mut head).map_err(|e| format!("read: {}", e))?;
    let text = String::from_utf8_lossy(&head[..n]);
    text.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("no HTTP status in {:?}", text))
}

/// Post one click to the daemon on its own thread: a click never waits on the network. Skipped
/// when `DSYNC_UI_USAGE` turns reporting off. Returns the sending thread: a caller about to exit
/// (Quit) joins it, or the click is lost with the process (each step is bounded by 1 s).
pub fn report_click(action: Action, addr: SocketAddr) -> Option<std::thread::JoinHandle<()>> {
    if !usage_enabled(std::env::var("DSYNC_UI_USAGE").ok().as_deref()) {
        return None;
    }
    let control = action.control();
    let spawned =
        std::thread::Builder::new()
            .name("ui-usage".into())
            .spawn(
                move || match post_usage(addr, control, Duration::from_secs(1)) {
                    Ok(204) => {}
                    Ok(code) => {
                        eprintln!("dsync-tray: usage of {} answered HTTP {}", control, code)
                    }
                    Err(e) => eprintln!("dsync-tray: usage of {} not sent: {}", control, e),
                },
            );
    match spawned {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!(
                "dsync-tray: usage of {} not sent: no thread: {}",
                control, e
            );
            None
        }
    }
}

#[cfg(test)]
mod tests;
