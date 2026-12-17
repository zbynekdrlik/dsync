//! dsync#237 — keep the board clock (RTC) in step with the disciplined system clock.
//!
//! dsync disciplines and steps the system clock, but on Linux the kernel writes the RTC (its
//! 11-minute sync, `CONFIG_RTC_SYSTOHC`) only while the clock is marked synchronized, i.e.
//! `STA_UNSYNC` is clear. dsync never cleared it (and every `clock_settime` sets it again), so the
//! RTC drifted for the whole uptime and every boot started 1-2 minutes off until dsync's first step.
//!
//! The decision is pure and lives here:
//! - [`RtcKeep`]: while the clock is good (the [41] phase lock), mark it synchronized every
//!   [`REASSERT_EVERY`]; the kernel's own `maxerror` growth (500 µs/s up to 16 s) un-marks it
//!   ~9 h after dsync stops or loses the lock, with no action needed.
//! - [`foreign_keeper`]: another time service that writes the RTC (chrony, ntpd, timesyncd) is
//!   left alone.
//! - [`rtc_offset_s`]: RTC − system clock for `/api/status`.
//!
//! The OS glue (`adjtimex`, `/proc`, `/sys/class/rtc`) is in `clock/linux.rs` and
//! [`linux`] below. Windows writes the RTC itself when the time is set: nothing to do there.

use std::time::{Duration, Instant};

/// How often the clock is marked synchronized while it is good. A dsync step sets `STA_UNSYNC`
/// again (the kernel's `ntp_clear`), so this also bounds how long after a step the kernel's RTC
/// sync is off.
pub const REASSERT_EVERY: Duration = Duration::from_secs(60);

/// After a failed mark, try again after this long (one WARN per failure streak).
pub const RETRY_AFTER: Duration = Duration::from_secs(10);

/// The `maxerror` dsync reports with the mark (µs). The kernel adds 500 µs/s and marks the clock
/// unsynchronized past 16 s, so a mark keeps the RTC sync on for ~9 h unless renewed.
pub const MARK_MAXERROR_US: i64 = 100_000;

/// The `esterror` dsync reports with the mark (µs): an honest bound on the wall's error while the
/// [41] phase lock holds (well under 1 ms against the fleet line).
pub const MARK_ESTERROR_US: i64 = 1_000;

/// Process names (`/proc/<pid>/comm`, at most 15 characters) of services that write the RTC
/// themselves. `chronyd` only with its `rtcsync` directive (else it does not touch the RTC).
const FOREIGN_ALWAYS: [&str; 3] = ["ntpd", "systemd-timesyn", "ntpsec"];

/// Who keeps the RTC on this box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keeper {
    /// dsync marks the clock synchronized; the kernel writes the RTC.
    Dsync,
    /// Another service does it; dsync leaves the kernel status alone.
    Foreign(String),
}

impl Keeper {
    /// The name `/api/status` publishes.
    pub fn name(&self) -> &str {
        match self {
            Keeper::Dsync => "dsync",
            Keeper::Foreign(name) => name,
        }
    }
}

/// The service that writes the RTC, if another one runs. `comms` are the running processes'
/// names; `chrony_conf` the text of chrony's configuration (with its included files), if read.
pub fn foreign_keeper<S: AsRef<str>>(comms: &[S], chrony_conf: Option<&str>) -> Option<String> {
    for comm in comms {
        let comm = comm.as_ref().trim();
        if FOREIGN_ALWAYS.contains(&comm) {
            return Some(comm.to_string());
        }
        if comm == "chronyd" && chrony_conf.is_some_and(chrony_writes_rtc) {
            return Some("chronyd".to_string());
        }
    }
    None
}

/// Whether a chrony configuration has an active `rtcsync` directive.
fn chrony_writes_rtc(conf: &str) -> bool {
    conf.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#')
            && !line.starts_with('!')
            && !line.starts_with(';')
            && line.split_whitespace().next() == Some("rtcsync")
    })
}

/// The kernel's `STA_UNSYNC` status bit (`include/uapi/linux/timex.h`), the same on every
/// platform; spelled out so the status arithmetic compiles and is tested off Linux too.
pub const STA_UNSYNC: i32 = 0x0040;

/// The status word a mark writes: the current one with only `STA_UNSYNC` cleared. Keeping every
/// other bit matters: `ADJ_STATUS` replaces the whole word, and a bit like `STA_PLL` or
/// `STA_NANO` set by someone else must survive.
pub fn synchronized_status(current: i32) -> i32 {
    current & !STA_UNSYNC
}

/// RTC − system clock, in whole seconds (the RTC counts whole seconds; the system clock is
/// floored to its second, so 0 means "the same second"). Positive: the RTC is ahead.
pub fn rtc_offset_s(rtc_epoch_s: i64, wall_ns: i64) -> i64 {
    rtc_epoch_s - wall_ns.div_euclid(1_000_000_000)
}

/// The re-assert schedule. Disabled until [`RtcKeep::enable`]: a controller under test, a
/// Windows box and a box with a foreign keeper never mark anything.
#[derive(Debug, Default)]
pub struct RtcKeep {
    enabled: bool,
    last_mark: Option<Instant>,
    /// When a failing streak started its wait (`None`: the last mark worked).
    failed_at: Option<Instant>,
    /// Whether the clock was marked at least once since it last became good (for the log).
    marking: bool,
}

impl RtcKeep {
    /// Turn the keeping on (dsync is the keeper on this box).
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Whether to mark the clock synchronized now. `clock_good`: the [41] phase lock holds.
    /// The clock turning bad forgets the schedule, so the next good moment marks at once.
    pub fn due(&mut self, now: Instant, clock_good: bool) -> bool {
        if !self.enabled {
            return false;
        }
        if !clock_good {
            self.last_mark = None;
            self.marking = false;
            return false;
        }
        if let Some(at) = self.failed_at {
            return now.saturating_duration_since(at) >= RETRY_AFTER;
        }
        match self.last_mark {
            None => true,
            Some(at) => now.saturating_duration_since(at) >= REASSERT_EVERY,
        }
    }

    /// A mark succeeded. Returns `true` for the first mark since the clock became good (log it).
    pub fn marked(&mut self, now: Instant) -> bool {
        self.last_mark = Some(now);
        self.failed_at = None;
        let first = !self.marking;
        self.marking = true;
        first
    }

    /// A mark failed. Returns `true` for the first failure of a streak (WARN once).
    pub fn failed(&mut self, now: Instant) -> bool {
        let first = self.failed_at.is_none();
        self.failed_at = Some(now);
        first
    }
}

/// Who keeps this box's RTC, read once at start: `None` on a box with no RTC (and off Linux,
/// where the OS writes the RTC itself), another time service if one writes it, else dsync.
pub fn detect_keeper() -> Option<Keeper> {
    #[cfg(target_os = "linux")]
    {
        linux::rtc_epoch_s()?;
        let names = linux::process_names();
        let chrony = if names.iter().any(|n| n == "chronyd") {
            linux::chrony_conf()
        } else {
            None
        };
        Some(match foreign_keeper(&names, chrony.as_deref()) {
            Some(name) => Keeper::Foreign(name),
            None => Keeper::Dsync,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// `/api/status.rtc`: who keeps the RTC and its offset now (`None` with no keeper to report).
pub fn status_view(keeper: Option<&str>) -> Option<serde_json::Value> {
    let keeper = keeper?;
    #[cfg(target_os = "linux")]
    let offset = linux::rtc_epoch_s().map(|rtc| rtc_offset_s(rtc, wall_now_ns()));
    #[cfg(not(target_os = "linux"))]
    let offset: Option<i64> = None;
    Some(serde_json::json!({ "keeper": keeper, "offset_s": offset }))
}

#[cfg(target_os = "linux")]
fn wall_now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// The OS reads the decision needs (Linux only).
#[cfg(target_os = "linux")]
pub mod linux {
    use std::path::Path;

    /// The running processes' names, from `/proc/<pid>/comm`.
    pub fn process_names() -> Vec<String> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
            .map(|s| s.trim().to_string())
            .collect()
    }

    /// chrony's configuration with the files it includes from `/etc/chrony/conf.d` and
    /// `/etc/chrony/sources.d` (Debian/Ubuntu) — `None` when there is none.
    pub fn chrony_conf() -> Option<String> {
        let mut text = String::new();
        for main in ["/etc/chrony/chrony.conf", "/etc/chrony.conf"] {
            if let Ok(t) = std::fs::read_to_string(main) {
                text.push_str(&t);
                text.push('\n');
            }
        }
        for dir in ["/etc/chrony/conf.d", "/etc/chrony/sources.d"] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    if let Ok(t) = std::fs::read_to_string(e.path()) {
                        text.push_str(&t);
                        text.push('\n');
                    }
                }
            }
        }
        (!text.is_empty()).then_some(text)
    }

    /// The RTC's time in seconds since the epoch (`/sys/class/rtc/rtc0/since_epoch`), `None`
    /// when the box has no RTC or it is unreadable.
    pub fn rtc_epoch_s() -> Option<i64> {
        read_epoch(Path::new("/sys/class/rtc/rtc0/since_epoch"))
    }

    fn read_epoch(path: &Path) -> Option<i64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_rtc_epoch_is_read_and_a_missing_one_is_none_237() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("since_epoch");
            std::fs::write(&p, "1797494818\n").unwrap();
            assert_eq!(read_epoch(&p), Some(1_797_494_818));
            std::fs::write(&p, "garbage").unwrap();
            assert_eq!(read_epoch(&p), None);
            assert_eq!(read_epoch(&dir.path().join("absent")), None);
        }

        #[test]
        fn this_process_is_in_the_process_list_237() {
            let names = process_names();
            assert!(!names.is_empty());
            let me = std::fs::read_to_string("/proc/self/comm").unwrap();
            assert!(names.iter().any(|n| n == me.trim()));
        }
    }
}

#[cfg(test)]
mod tests;
